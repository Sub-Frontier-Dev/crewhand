//! The connection to an OpenAI-compatible model server: one streamed chat completion, with
//! retries for errors that can pass, such as a server that starts again. It owns the rules of
//! which answers pass, which refuse for reasons of the account, and how long to wait between tries.
//! The body and the chunks of the answer are in the format of the server, which `wire` owns.

use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow};
use serde_json::Value;

pub(crate) use crewhand_protocol::Why;

use crate::config::Endpoint;
use crate::wire::{Chunk, Collector, Lenient, Reply, Usage};

pub(crate) use crewhand_protocol::run::Totals;

/// Adds one request with its tokens to the totals of a worker.
pub(crate) fn count(totals: &mut Totals, usage: &Usage) {
    totals.requests += 1;
    totals.input_tokens += usage.input;
    totals.cached_tokens += usage.cached;
    totals.output_tokens += usage.output;
}

/// The error of a request that the model server did not serve, with what the server said. `worker`
/// gives each `Why` its own status and puts this into the outcome.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Unserved {
    pub why: Why,
    /// The name of the endpoint of the request.
    pub endpoint: String,
    /// The status of the last answer of the server. None when no answer came.
    pub http_status: Option<u16>,
    /// The words of the server, or what went wrong without an answer.
    pub message: String,
    /// The wait that the server asked for in its last answer.
    pub retry_after_secs: Option<u64>,
    said: String,
}

impl Unserved {
    /// What the server said, in the form of the outcome.
    pub(crate) fn server(&self) -> crewhand_protocol::run::Server {
        crewhand_protocol::run::Server { endpoint: self.endpoint.clone(), http_status: self.http_status, message: self.message.clone(), retry_after_secs: self.retry_after_secs }
    }
}

impl std::fmt::Display for Unserved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.said)
    }
}

impl std::error::Error for Unserved {}

/// The most characters of an error body that an error names.
const EXCERPT_CHARS: usize = 500;

/// An answer of the server with an error status: the status, the words of the server and the
/// wait that it asks for.
#[derive(Debug)]
struct Answered {
    status: u16,
    message: String,
    wait: Option<Duration>,
}

enum Failure {
    /// Worth another try: no connection, a stopped stream, 429, 5xx, or a refusal with a wait.
    Passing(anyhow::Error, Option<Answered>),
    Refused(anyhow::Error, Answered),
    Final(anyhow::Error),
}

#[derive(Debug, PartialEq)]
enum Class {
    Passing,
    Refused,
    Final,
}

/// The kind of an answer with an error status. 401, 402 and 403 say that the key, the credit or
/// the plan does not allow the request. A server also uses 403 for a content filter, and that too
/// fails again on each try. A wait with such a status says that the refusal ends then, as for a
/// budget of requests in flight. 400, 404, 413 and 422 refuse the request itself.
fn classify(status: u16, wait: bool) -> Class {
    match status {
        429 | 500..=599 => Class::Passing,
        401..=403 if wait => Class::Passing,
        401..=403 => Class::Refused,
        _ => Class::Final,
    }
}

/// The wait that an answer asks for: `retry-after-ms`, which some servers send, or else `Retry-After`.
fn server_wait(headers: &reqwest::header::HeaderMap, now: SystemTime) -> Option<Duration> {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(ms) = text("retry-after-ms").and_then(|v| v.trim().parse::<f64>().ok()).filter(|ms| ms.is_finite() && *ms >= 0.0) {
        return Some(Duration::from_secs_f64(ms / 1000.0));
    }
    text("retry-after").and_then(|value| retry_after(value, now))
}

/// A value of `Retry-After`: seconds, or an HTTP date in the form of RFC 9110 (IMF-fixdate). A date
/// in the past is no wait. Another form is no wait either.
fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<f64>() {
        return (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs));
    }
    Some(http_date(value)?.duration_since(now).unwrap_or(Duration::ZERO))
}

/// An IMF-fixdate such as `Sun, 06 Nov 1994 08:49:37 GMT`.
fn http_date(text: &str) -> Option<SystemTime> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (_weekday, rest) = text.split_once(", ")?;
    let parts: Vec<&str> = rest.split(' ').collect();
    let [day, month, year, time, "GMT"] = parts.as_slice() else { return None };
    let month = MONTHS.iter().position(|m| m == month)? as i64 + 1;
    let (day, year): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    let clock: Vec<i64> = time.split(':').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    let [hour, minute, second] = clock.as_slice() else { return None };
    if !(1..=31).contains(&day) || *hour > 23 || *minute > 59 || *second > 60 {
        return None;
    }
    // Days since 1970 of a date of the proleptic Gregorian calendar, by eras of 400 years.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let of_era = y - era * 400;
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(secs).ok()?))
}

/// The wait before the next try. The own delay gets a random part (`jitter` from 0 to 1 takes it
/// from half to all of it), so that the workers of one server do not all try again at once. The
/// server's wait counts when it is longer. None: the server asks for a longer wait than `cap`,
/// and a try before then would fail again.
fn pause(own: Duration, jitter: f64, server: Option<Duration>, cap: Duration) -> Option<Duration> {
    let own = own.mul_f64(0.5 + jitter.clamp(0.0, 1.0) / 2.0);
    match server {
        Some(server) if server > cap => None,
        Some(server) => Some(own.max(server)),
        None => Some(own),
    }
}

/// A number from 0 to 1. A v4 uuid holds 122 random bits of the system's source. The top bits of
/// its second half are fixed, so the low 53 bits make the number.
fn jitter() -> f64 {
    const BITS: u64 = 1 << 53;
    (uuid::Uuid::new_v4().as_u64_pair().1 & (BITS - 1)) as f64 / BITS as f64
}

/// The words of the server in an error body: the `message` of its error object, or else the
/// start of the text.
fn server_message(text: &str) -> String {
    let parsed = serde_json::from_str::<Lenient<Chunk>>(text).ok().and_then(|chunk| chunk.0).and_then(|chunk| chunk.error_message());
    parsed.unwrap_or_else(|| text.trim().chars().take(EXCERPT_CHARS).collect())
}

async fn once(client: &reqwest::Client, endpoint: &Endpoint, body: &Value) -> Result<Reply, Failure> {
    let mut request = client.post(format!("{}/chat/completions", endpoint.base_url.trim_end_matches('/'))).json(body);
    if let Some(key) = crate::config::bearer(endpoint) {
        request = request.bearer_auth(key);
    }
    for (name, value) in &endpoint.headers {
        request = request.header(name, value);
    }
    let idle = Duration::from_millis(endpoint.idle_timeout_ms.max(1000));
    let mut response = match tokio::time::timeout(idle, request.send()).await {
        Err(_) => return Err(Failure::Passing(anyhow!("the model server sent no answer for {} s", idle.as_secs()), None)),
        Ok(Err(e)) => return Err(Failure::Passing(anyhow!("cannot reach the model server: {e}"), None)),
        Ok(Ok(r)) => r,
    };
    let status = response.status();
    if !status.is_success() {
        let wait = server_wait(response.headers(), SystemTime::now());
        // The status alone decides the kind of the failure, so a body that stops early gives the words that came.
        let mut body = Vec::new();
        while let Ok(true) = more(&mut response, idle, &mut body).await {}
        let text = String::from_utf8_lossy(&body);
        let error = anyhow!("the model server answered {status}: {}", text.chars().take(EXCERPT_CHARS).collect::<String>());
        let answered = Answered { status: status.as_u16(), message: server_message(&text), wait };
        return Err(match classify(answered.status, wait.is_some()) {
            Class::Passing => Failure::Passing(error, Some(answered)),
            Class::Refused => Failure::Refused(error, answered),
            Class::Final => Failure::Final(error),
        });
    }
    let streamed = response.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("event-stream"));
    let headers = recorded_headers(response.headers(), &endpoint.record_headers);
    let mut collector = Collector::default();
    let mut reply = if streamed {
        read_stream(response, collector, idle).await?
    } else {
        let mut body = Vec::new();
        while more(&mut response, idle, &mut body).await? {}
        let whole: Lenient<Chunk> = serde_json::from_slice(&body).map_err(|e| Failure::Passing(anyhow!("a broken answer of the model server: {e}"), None))?;
        collector.add(whole.0.unwrap_or_default()).map_err(broken)?;
        ended(true, collector.finish())?
    };
    reply.served.headers = headers;
    Ok(reply)
}

/// The most bytes of the value of one recorded header. A header can be long, and the session
/// records it with each answer.
const RECORDED_HEADER_BYTES: usize = 512;

/// The headers of an answer that `names` lists, under the names as given. Several values of one
/// name are joined with `, `, as HTTP allows. A header that the answer does not have is left out.
fn recorded_headers(headers: &reqwest::header::HeaderMap, names: &[String]) -> std::collections::BTreeMap<String, String> {
    let mut recorded = std::collections::BTreeMap::new();
    for name in names {
        let values: Vec<String> = headers.get_all(name.as_str()).iter().map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).collect();
        if values.is_empty() {
            continue;
        }
        let value = values.join(", ");
        let cut = value.floor_char_boundary(RECORDED_HEADER_BYTES);
        recorded.insert(name.clone(), value.get(..cut).unwrap_or(&value).to_string());
    }
    recorded
}

/// An answer that the collector refused fails like a stream that broke: the next try can be whole.
fn broken(why: crate::wire::Broken) -> Failure {
    Failure::Passing(anyhow!("the model server sent a broken answer: {why}"), None)
}

/// Adds the next bytes of the body of an answer to `body`, and says whether any came. It is the one
/// reader of a body, so each kind of answer has the limit: a body that stays quiet for `idle` or
/// breaks is a failure that can pass.
async fn more(response: &mut reqwest::Response, idle: Duration, body: &mut Vec<u8>) -> Result<bool, Failure> {
    match tokio::time::timeout(idle, response.chunk()).await {
        Err(_elapsed) => Err(Failure::Passing(anyhow!("the stream of the model server was quiet for {} s", idle.as_secs()), None)),
        Ok(Err(e)) => Err(Failure::Passing(anyhow!("the stream of the model server broke: {e}"), None)),
        Ok(Ok(None)) => Ok(false),
        Ok(Ok(Some(bytes))) => {
            body.extend_from_slice(&bytes);
            Ok(true)
        }
    }
}

/// Reads the event stream of an answer into one reply. A stream that stays quiet for `idle`,
/// breaks, sends an error, ends in the middle of the answer or ends without one is a failure that can pass.
async fn read_stream(mut response: reqwest::Response, mut collector: Collector, idle: Duration) -> Result<Reply, Failure> {
    let mut pending: Vec<u8> = Vec::new();
    let mut done = false;
    let mut open = true;
    while !done && open {
        open = more(&mut response, idle, &mut pending).await?;
        if !open {
            // The end of the stream ends its last line too.
            pending.push(b'\n');
        }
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
                return Err(if crate::compact::is_overflow(&error.to_string()) { Failure::Final(error) } else { Failure::Passing(error, None) });
            }
            collector.add(chunk).map_err(broken)?;
        }
    }
    ended(done, collector.finish())
}

/// The reply of an answer that ended, if the answer is whole. `marked` says that the answer came
/// to its end: the end marker of a stream, or a body that is not a stream.
fn ended(marked: bool, reply: Reply) -> Result<Reply, Failure> {
    match stream_end(marked, &reply) {
        StreamEnd::Whole => {
            if reply.finish.is_empty() {
                // The marker alone does not prove a whole answer: a gateway can send it after its own server cut the answer.
                eprintln!("crewhand: the stream of the model server ended with its end marker but without a finish reason. The answer can be incomplete.");
            }
            Ok(reply)
        }
        StreamEnd::Cut => Err(Failure::Passing(anyhow!("the stream of the model server ended before the end of the answer"), None)),
        StreamEnd::Filtered => Err(Failure::Passing(anyhow!("the content filter of the model server stopped the answer before its end"), None)),
        StreamEnd::Empty => Err(Failure::Passing(anyhow!("the stream of the model server ended without an answer"), None)),
    }
}

/// How the stream of an answer ended.
#[derive(Debug, PartialEq)]
enum StreamEnd {
    Whole,
    /// The connection closed in the middle of the answer.
    Cut,
    /// The server stopped the answer itself, and what it sent can stop in the middle of a sentence.
    Filtered,
    Empty,
}

/// A server ends an answer with a finish reason, with the end marker of the stream, or with both.
/// A stream with neither was cut on the way: what it holds can stop in the middle of a text or of
/// the arguments of a call, so it is no answer. Neither is an answer that the content filter of the
/// server stopped. An answer that reached the output limit is one: the loop can ask the model to go on.
fn stream_end(marked: bool, reply: &Reply) -> StreamEnd {
    if reply.finish.is_empty() && reply.text.is_empty() && reply.calls.is_empty() && reply.reasoning.is_empty() {
        StreamEnd::Empty
    } else if !marked && reply.finish.is_empty() {
        StreamEnd::Cut
    } else if reply.stopped_by_filter() {
        StreamEnd::Filtered
    } else {
        StreamEnd::Whole
    }
}

impl Unserved {
    fn error(why: Why, endpoint: &Endpoint, answered: Option<Answered>, message: String, said: String) -> anyhow::Error {
        let (http_status, retry_after_secs) = (answered.as_ref().map(|a| a.status), answered.as_ref().and_then(|a| a.wait).map(|w| w.as_secs() + u64::from(w.subsec_nanos() > 0)));
        let message = answered.map_or(message, |a| a.message);
        anyhow::Error::new(Unserved { why, endpoint: endpoint.name.clone(), http_status, message, retry_after_secs, said })
    }
}

/// One request with the retries of `endpoint.retry`. An error of the kind `Unserved` says that the
/// server did not serve it: no answer in all tries, or a refusal for reasons of the account.
pub(crate) async fn complete(client: &reqwest::Client, endpoint: &Endpoint, body: &Value) -> Result<Reply> {
    let retry = &endpoint.retry;
    let (mut delay, cap) = (Duration::from_millis(retry.first_delay_ms.max(100)), Duration::from_millis(retry.max_server_wait_ms));
    let mut tries = 0;
    loop {
        let (error, answered) = match once(client, endpoint, body).await {
            Ok(reply) => return Ok(reply),
            Err(Failure::Final(e)) => return Err(e),
            Err(Failure::Refused(e, answered)) => {
                let said = format!("{e} (the endpoint {} refuses it for reasons of the account, so it gets no other try)", endpoint.name);
                return Err(Unserved::error(Why::Refused, endpoint, Some(answered), e.to_string(), said));
            }
            Err(Failure::Passing(e, answered)) => (e, answered),
        };
        tries += 1;
        let server = answered.as_ref().and_then(|a| a.wait);
        let Some(wait) = pause(delay, jitter(), server, cap).filter(|_| tries <= retry.max) else {
            let said = match server.filter(|s| *s > cap) {
                Some(long) => format!("{error} (after {tries} tries, and the server asks to wait {} s)", long.as_secs()),
                None => format!("{error} (after {tries} tries)"),
            };
            return Err(Unserved::error(Why::NoService, endpoint, answered, error.to_string(), said));
        };
        eprintln!("crewhand: {error}. Try {} of {} in {:.1} s.", tries + 1, retry.max + 1, wait.as_secs_f64());
        tokio::time::sleep(wait).await;
        delay = (delay * 2).min(Duration::from_millis(retry.max_delay_ms).max(delay));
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
            name: "paid".into(),
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            idle_timeout_ms: 5000,
            retry: crate::config::Retry { max: 2, first_delay_ms: 10, max_delay_ms: 20, max_server_wait_ms: 5000 },
            ..Endpoint::default()
        };
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            for answer in answers {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let mut buffer = [0u8; 65536];
                #[expect(clippy::let_underscore_must_use, reason = "the test server answers the same whatever the request holds")]
                let _ = socket.read(&mut buffer).await;
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                socket.write_all(answer.as_bytes()).await.unwrap();
                #[expect(clippy::let_underscore_must_use, reason = "a client that closed the connection first is no error")]
                let _ = socket.shutdown().await;
            }
        });
        (endpoint, count)
    }

    fn http(status: &str, kind: &str, body: &str) -> String {
        headed(status, kind, "", body)
    }

    /// An answer with more header lines, each ending in `\r\n`.
    fn headed(status: &str, kind: &str, headers: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    fn unserved(error: &anyhow::Error) -> Option<&Unserved> {
        error.downcast_ref::<Unserved>()
    }

    fn requests(count: &std::sync::atomic::AtomicUsize) -> usize {
        count.load(std::sync::atomic::Ordering::SeqCst)
    }

    const OK: &str = r#"{"choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}]}"#;

    /// A server that sends `answer` to each request and then keeps the connection open without
    /// another byte.
    async fn stalled(answer: String) -> Endpoint {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = [0u8; 65536];
                #[expect(clippy::let_underscore_must_use, reason = "the test server answers the same whatever the request holds")]
                let _ = socket.read(&mut buffer).await;
                socket.write_all(answer.as_bytes()).await.unwrap();
                held.push(socket);
            }
        });
        Endpoint { name: "paid".into(), base_url, idle_timeout_ms: 1000, retry: crate::config::Retry { max: 0, ..Default::default() }, ..Endpoint::default() }
    }

    #[tokio::test]
    async fn an_answer_whose_body_stops_in_the_middle_ends_the_try_after_the_idle_time() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let begun = |status: &str, kind: &str, body: &str| format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: 5000\r\n\r\n{body}");
        let cases = [
            (begun("200 OK", "application/json", "{\"choices\": ["), Some((Why::NoService, None, "the stream of the model server was quiet for 1 s"))),
            (begun("200 OK", "application/json", ""), Some((Why::NoService, None, "the stream of the model server was quiet for 1 s"))),
            (begun("200 OK", "text/event-stream", "data: {}\n\n"), Some((Why::NoService, None, "the stream of the model server was quiet for 1 s"))),
            // The status of an error answer is known, so it decides, with the words that came.
            (begun("500 Down", "text/plain", "out of mem"), Some((Why::NoService, Some(500), "out of mem"))),
            (begun("402 Payment Required", "text/plain", ""), Some((Why::Refused, Some(402), ""))),
            (begun("400 Bad Request", "text/plain", "no such model"), None),
        ];
        let tries = cases.map(|(answer, want)| {
            let client = &client;
            async move {
                let endpoint = stalled(answer.clone()).await;
                let body = json!({});
                let error =
                    tokio::time::timeout(Duration::from_secs(5), complete(client, &endpoint, &body)).await.unwrap_or_else(|_| panic!("the try did not end: {answer}")).unwrap_err();
                assert_eq!(unserved(&error).map(|u| (u.why, u.http_status, u.message.as_str())), want, "{error}");
            }
        });
        futures_util::future::join_all(tries).await;
        // A connection that closes in the middle of a body has the same kinds.
        for (status, body, want) in
            [("200 OK", "{\"choices\": [", Some((Why::NoService, None))), ("500 Down", "out of mem", Some((Why::NoService, Some(500)))), ("400 Bad Request", "no such model", None)]
        {
            let (mut endpoint, _) = server(vec![begun(status, "application/json", body)]).await;
            endpoint.retry.max = 0;
            let error = complete(&client, &endpoint, &json!({})).await.unwrap_err();
            assert_eq!(unserved(&error).map(|u| (u.why, u.http_status)), want, "{error}");
            assert!(status.starts_with("200") || error.to_string().contains(body), "the words that came: {error}");
        }
    }

    #[tokio::test]
    async fn an_answer_with_a_tool_call_past_the_limit_fails_the_try_and_the_next_try_can_serve() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let call = r#"{"choices": [{"delta": {"tool_calls": [{"index": 4000000000, "id": "c", "function": {"name": "read", "arguments": "{}"}}]}}]}"#;
        let stream = || http("200 OK", "text/event-stream", &format!("data: {call}\n\ndata: [DONE]\n\n"));
        let (endpoint, count) = server(vec![stream(), http("200 OK", "application/json", OK)]).await;
        let reply = complete(&client, &endpoint, &json!({})).await.unwrap();
        assert_eq!((reply.text.as_str(), requests(&count)), ("hi", 2), "the second try is whole");
        // Each kind of answer goes through the same limit: a stream, and a body that is one chunk.
        let body = r#"{"choices": [{"message": {"tool_calls": [{"index": 256, "function": {"name": "read", "arguments": "{}"}}]}}]}"#;
        let (endpoint, count) = server(vec![stream(), http("200 OK", "application/json", body), stream()]).await;
        let error = complete(&client, &endpoint, &json!({})).await.unwrap_err();
        assert!(error.to_string().contains("a broken answer: it has a tool call with the index 4000000000, and an answer has at most 256 tool calls"), "{error}");
        assert_eq!(requests(&count), 3);
    }

    #[tokio::test]
    async fn the_reply_holds_the_headers_that_the_endpoint_records_as_the_answer_sent_them() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let long = "b".repeat(RECORDED_HEADER_BYTES + 40);
        let headers = format!("X-Request-Id: req-1\r\nx-hop: a\r\nx-hop: b\r\nx-long: {long}\r\nx-other: not-asked\r\n");
        let chunk = r#"{"choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]}"#;
        let streamed = headed("200 OK", "text/event-stream", &headers, &format!("data: {chunk}\n\ndata: [DONE]\n\n"));
        let whole = headed("200 OK", "application/json", &headers, OK);
        for answer in [streamed, whole] {
            let (mut endpoint, _) = server(vec![answer]).await;
            endpoint.record_headers = vec!["x-request-id".into(), "X-Hop".into(), "x-long".into(), "x-missing".into()];
            let reply = complete(&client, &endpoint, &json!({})).await.unwrap();
            let expected: std::collections::BTreeMap<String, String> =
                [("x-request-id", "req-1".to_string()), ("X-Hop", "a, b".to_string()), ("x-long", long.get(..RECORDED_HEADER_BYTES).unwrap().to_string())]
                    .into_iter()
                    .map(|(n, v)| (n.to_string(), v))
                    .collect();
            assert_eq!((reply.text.as_str(), &reply.served.headers), ("hi", &expected));
        }
        let (endpoint, _) = server(vec![headed("200 OK", "application/json", &headers, OK)]).await;
        assert!(complete(&client, &endpoint, &json!({})).await.unwrap().served.headers.is_empty(), "without the setting, no header");
    }

    #[test]
    fn a_recorded_header_is_cut_at_a_character_and_a_value_that_is_not_text_is_kept_as_far_as_it_reads() {
        let mut headers = reqwest::header::HeaderMap::new();
        let wide = "ä".repeat(RECORDED_HEADER_BYTES);
        headers.insert("x-wide", reqwest::header::HeaderValue::from_bytes(wide.as_bytes()).unwrap());
        headers.insert("x-bytes", reqwest::header::HeaderValue::from_bytes(b"ok\xff").unwrap());
        let recorded = recorded_headers(&headers, &["x-wide".into(), "x-bytes".into()]);
        assert_eq!(recorded["x-wide"], "ä".repeat(RECORDED_HEADER_BYTES / 2));
        assert_eq!(recorded["x-bytes"], "ok\u{fffd}");
    }

    #[tokio::test]
    async fn a_server_that_never_serves_in_all_tries_gives_the_kind_no_service() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let busy = || http("503 Busy", "text/plain", "later");
        let (endpoint, count) = server(vec![busy(), busy(), busy()]).await;
        let error = complete(&client, &endpoint, &json!({})).await.unwrap_err();
        assert!(error.to_string().ends_with("(after 3 tries)"), "{error}");
        let want = Unserved { why: Why::NoService, endpoint: "paid".into(), http_status: Some(503), message: "later".into(), retry_after_secs: None, said: error.to_string() };
        assert_eq!(unserved(&error), Some(&want));
        assert_eq!(requests(&count), 3);
        let (endpoint, _) = server(vec![http("429 Slow", "text/plain", "later"), busy(), "".into()]).await;
        let error = complete(&client, &endpoint, &json!({})).await.unwrap_err();
        assert_eq!(unserved(&error).map(|u| (u.why, u.http_status)), Some((Why::NoService, None)), "429, 503 and a closed connection: {error}");
        // No server at all: the listener is gone when the request comes.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gone = Endpoint {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            retry: crate::config::Retry { max: 1, first_delay_ms: 10, max_delay_ms: 10, ..Default::default() },
            ..Endpoint::default()
        };
        drop(listener);
        let error = complete(&client, &gone, &json!({})).await.unwrap_err();
        let found = unserved(&error).unwrap();
        assert_eq!((found.why, found.endpoint.as_str(), found.http_status), (Why::NoService, "default", None));
        assert!(found.message.starts_with("cannot reach the model server") && error.to_string().contains("cannot reach the model server"), "{error}");
    }

    #[tokio::test]
    async fn passing_errors_are_tried_again_and_others_are_not() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ok = http("200 OK", "application/json", OK);
        // 503 and 429 pass, an answer without a stream is read whole.
        let (endpoint, count) = server(vec![http("503 Busy", "text/plain", "later"), http("429 Slow", "text/plain", "later"), ok.clone()]).await;
        let reply = complete(&client, &endpoint, &json!({})).await.unwrap();
        assert_eq!((reply.text.as_str(), reply.finish.as_str(), requests(&count)), ("hi", "stop", 3));
        // A 400 is final: no second try, and no kind of its own.
        for status in ["400 Bad", "404 Missing", "413 Large", "422 Unprocessable"] {
            let (endpoint, count) = server(vec![http(status, "text/plain", "bad request"), ok.clone()]).await;
            let error = complete(&client, &endpoint, &json!({})).await.unwrap_err();
            assert!(error.to_string().contains(status.get(..3).unwrap()) && error.to_string().contains("bad request"), "{error}");
            assert!(unserved(&error).is_none(), "{status}: a refused request is no lost service and no refusal of the account");
            assert_eq!(requests(&count), 1, "{status}");
        }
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
        assert_eq!(requests(&count), 1, "no second try of a request that is too long");
    }

    #[tokio::test]
    async fn a_stream_that_ends_in_the_middle_of_an_answer_is_tried_again() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let whole = http("200 OK", "text/event-stream", "data: {\"choices\": [{\"delta\": {\"content\": \"yes\"}, \"finish_reason\": \"stop\"}]}\n\ndata: [DONE]\n\n");
        // The connection closed in a text, in the arguments of a call, and in the reasoning.
        let cuts = [
            r#"{"choices": [{"delta": {"content": "| b. Fields | `id`,"}}]}"#,
            r#"{"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "read", "arguments": "{\"file_path\": \"/ho"}}]}}]}"#,
            r#"{"choices": [{"delta": {"reasoning_content": "Let me write the"}}]}"#,
        ];
        for cut in cuts {
            let (endpoint, count) = server(vec![http("200 OK", "text/event-stream", &format!("data: {cut}\n\n")), whole.clone()]).await;
            let reply = complete(&client, &endpoint, &json!({})).await.unwrap();
            assert_eq!((reply.text.as_str(), reply.finish.as_str(), requests(&count)), ("yes", "stop", 2), "{cut}");
        }
        // An answer that the filter of the server stopped is cut too, in a stream and in a plain body.
        let filtered = http(
            "200 OK",
            "text/event-stream",
            "data: {\"choices\": [{\"delta\": {\"content\": \"8. Create the test with\"}, \"finish_reason\": \"content_filter\"}]}\n\ndata: [DONE]\n\n",
        );
        let filtered_body = http("200 OK", "application/json", r#"{"choices": [{"message": {"content": "8. Create"}, "finish_reason": "content_filter"}]}"#);
        for answer in [filtered, filtered_body] {
            let (endpoint, count) = server(vec![answer, whole.clone()]).await;
            let reply = complete(&client, &endpoint, &json!({})).await.unwrap();
            assert_eq!((reply.text.as_str(), reply.finish.as_str(), requests(&count)), ("yes", "stop", 2));
        }
        let always = http("200 OK", "text/event-stream", "data: {\"choices\": [{\"delta\": {\"content\": \"8.\"}, \"finish_reason\": \"content_filter\"}]}\n\ndata: [DONE]\n\n");
        let (endpoint, _) = server(vec![always.clone(), always.clone(), always]).await;
        let error = complete(&client, &endpoint, &json!({})).await.unwrap_err().to_string();
        assert!(error.contains("content filter") && error.contains("after 3 tries"), "a filter that stops each try fails the request, and no cut answer goes on: {error}");
        // The last line of a stream counts without a line break, whatever sign of the end it holds.
        let unbroken = [
            ("data: {\"choices\": [{\"delta\": {\"content\": \"a\"}, \"finish_reason\": \"stop\"}]}", "a"),
            ("data: {\"choices\": [{\"delta\": {\"content\": \"b\"}}]}\n\ndata: [DONE]", "b"),
            ("data: {\"choices\": [{\"delta\": {\"content\": \"c\"}}]}\r\n\r\ndata: {\"choices\": [{\"delta\": {\"content\": \"d\"}, \"finish_reason\": \"stop\"}]}\r", "cd"),
        ];
        for (stream, text) in unbroken {
            let (endpoint, count) = server(vec![http("200 OK", "text/event-stream", stream), whole.clone()]).await;
            assert_eq!((complete(&client, &endpoint, &json!({})).await.unwrap().text.as_str(), requests(&count)), (text, 1), "{stream}");
        }
        // One sign of the end is enough: servers differ in which one they send.
        let marker_only = http("200 OK", "text/event-stream", "data: {\"choices\": [{\"delta\": {\"content\": \"a\"}}]}\n\ndata: [DONE]\n\n");
        let reason_only = http("200 OK", "text/event-stream", "data: {\"choices\": [{\"delta\": {\"content\": \"b\"}, \"finish_reason\": \"length\"}]}\n\n");
        for (answer, text) in [(marker_only, "a"), (reason_only, "b")] {
            let (endpoint, count) = server(vec![answer, whole.clone()]).await;
            assert_eq!((complete(&client, &endpoint, &json!({})).await.unwrap().text.as_str(), requests(&count)), (text, 1));
        }
    }

    #[tokio::test]
    async fn a_refusal_for_reasons_of_the_account_ends_at_once_with_its_status_endpoint_and_message() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ok = http("200 OK", "application/json", OK);
        let cases = [
            ("401 Unauthorized", r#"{"error":{"code":"invalid_api_key","message":"Invalid or revoked API key.","type":"authentication_error"}}"#, "Invalid or revoked API key."),
            (
                "402 Payment Required",
                r#"{"error":{"message":"Insufficient credits. Add more using https://example.org/credits","code":402}}"#,
                "Insufficient credits. Add more using https://example.org/credits",
            ),
            ("403 Forbidden", r#"{"error":{"code":403,"message":"Key limit exceeded (total limit)."}}"#, "Key limit exceeded (total limit)."),
            ("403 Forbidden", "model not in your plan\n", "model not in your plan"),
        ];
        for (status, body, message) in cases {
            let (endpoint, count) = server(vec![http(status, "application/json", body), ok.clone()]).await;
            let error = complete(&client, &endpoint, &json!({})).await.unwrap_err();
            let found = unserved(&error).unwrap_or_else(|| panic!("{status}: {error}"));
            let code: u16 = status.get(..3).unwrap().parse().unwrap();
            assert_eq!((found.why, found.endpoint.as_str(), found.http_status, found.message.as_str(), found.retry_after_secs), (Why::Refused, "paid", Some(code), message, None));
            assert!(error.to_string().contains(status) && error.to_string().contains("the endpoint paid refuses it for reasons of the account"), "{error}");
            assert_eq!(requests(&count), 1, "{status}: no second try");
        }
    }

    #[tokio::test]
    async fn the_wait_of_the_server_counts_and_ends_the_tries_when_it_is_too_long() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ok = http("200 OK", "application/json", OK);
        // The own delay is 10 ms. The server asks for 1 s, in seconds and in milliseconds.
        for header in ["Retry-After: 1\r\n", "retry-after-ms: 1000\r\nRetry-After: 9\r\n"] {
            let (endpoint, count) = server(vec![headed("429 Slow", "text/plain", header, "slow down"), ok.clone()]).await;
            let started = std::time::Instant::now();
            assert_eq!(complete(&client, &endpoint, &json!({})).await.unwrap().text, "hi");
            assert!(started.elapsed() >= Duration::from_millis(1000) && started.elapsed() < Duration::from_secs(5), "{header:?}: {:?}", started.elapsed());
            assert_eq!(requests(&count), 2);
        }
        // A refusal with a wait is a budget that frees up, so it is tried again.
        let (endpoint, count) = server(vec![headed("402 Payment Required", "application/json", "Retry-After: 0\r\n", r#"{"error":{"message":"in flight"}}"#), ok.clone()]).await;
        assert_eq!(complete(&client, &endpoint, &json!({})).await.unwrap().text, "hi");
        assert_eq!(requests(&count), 2);
        // A wait above retry.max_server_wait_ms ends the tries at once, and the outcome names it.
        let (endpoint, count) = server(vec![headed("503 Busy", "text/plain", "Retry-After: 120\r\n", "maintenance"), ok.clone()]).await;
        let error = complete(&client, &endpoint, &json!({})).await.unwrap_err();
        let found = unserved(&error).unwrap();
        assert_eq!((found.why, found.http_status, found.retry_after_secs, found.message.as_str()), (Why::NoService, Some(503), Some(120), "maintenance"));
        assert!(error.to_string().ends_with("(after 1 tries, and the server asks to wait 120 s)"), "{error}");
        assert_eq!(requests(&count), 1);
        // When the tries end, the last wait of the server stays.
        let slow = || headed("429 Slow", "text/plain", "retry-after-ms: 20\r\n", "slow");
        let (endpoint, _) = server(vec![slow(), slow(), slow()]).await;
        let error = complete(&client, &endpoint, &json!({})).await.unwrap_err();
        assert_eq!(unserved(&error).map(|u| (u.why, u.retry_after_secs)), Some((Why::NoService, Some(1))), "{error}");
    }

    #[test]
    fn statuses_of_the_account_are_refusals_unless_the_server_names_a_wait() {
        let cases = [
            (429, false, Class::Passing),
            (429, true, Class::Passing),
            (500, false, Class::Passing),
            (503, true, Class::Passing),
            (599, false, Class::Passing),
            (401, false, Class::Refused),
            (402, false, Class::Refused),
            (403, false, Class::Refused),
            (402, true, Class::Passing),
            (403, true, Class::Passing),
            (400, false, Class::Final),
            (400, true, Class::Final),
            (404, false, Class::Final),
            (408, false, Class::Final),
            (413, false, Class::Final),
            (422, false, Class::Final),
            (600, false, Class::Final),
        ];
        for (status, wait, want) in cases {
            assert_eq!(classify(status, wait), want, "{status} {wait}");
        }
    }

    #[test]
    fn retry_after_is_seconds_or_an_http_date() {
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let now = at(1_445_412_480 - 90);
        let cases = [
            ("120", Some(Duration::from_secs(120))),
            (" 7 ", Some(Duration::from_secs(7))),
            ("0", Some(Duration::ZERO)),
            ("1.5", Some(Duration::from_millis(1500))),
            ("-3", None),
            ("soon", None),
            ("", None),
            ("Wed, 21 Oct 2015 07:28:00 GMT", Some(Duration::from_secs(90))),
            ("Wed, 21 Oct 2015 07:20:00 GMT", Some(Duration::ZERO)),
            ("Wed, 21 Oct 2015 07:28:00 UTC", None),
            ("Wednesday, 21-Oct-15 07:28:00 GMT", None),
            ("Wed, 32 Oct 2015 07:28:00 GMT", None),
            ("Wed, 21 Okt 2015 07:28:00 GMT", None),
        ];
        for (value, want) in cases {
            assert_eq!(retry_after(value, now), want, "{value:?}");
        }
        assert_eq!(http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(at(784_111_777)));
        assert_eq!(http_date("Tue, 29 Feb 2028 23:59:59 GMT"), Some(at(1_835_481_599)));
    }

    #[test]
    fn the_wait_is_the_own_delay_with_jitter_or_the_longer_wait_of_the_server_up_to_the_cap() {
        let ms = Duration::from_millis;
        let cap = ms(300_000);
        let cases = [
            (ms(1000), 0.0, None, Some(ms(500))),
            (ms(1000), 0.5, None, Some(ms(750))),
            (ms(1000), 1.0, None, Some(ms(1000))),
            (ms(1000), 2.0, None, Some(ms(1000))),
            (ms(1000), 1.0, Some(ms(3000)), Some(ms(3000))),
            (ms(1000), 1.0, Some(ms(200)), Some(ms(1000))),
            (ms(1000), 0.0, Some(cap), Some(cap)),
            (ms(1000), 0.0, Some(cap + ms(1)), None),
            (ms(1000), 0.0, Some(Duration::ZERO), Some(ms(500))),
        ];
        for (own, jitter, server, want) in cases {
            assert_eq!(pause(own, jitter, server, cap), want, "{own:?} {jitter} {server:?}");
        }
        let draws: Vec<f64> = (0..400).map(|_| jitter()).collect();
        assert!(draws.iter().all(|j| (0.0..1.0).contains(j)));
        assert!(draws.iter().any(|j| *j < 0.25) && draws.iter().any(|j| *j > 0.75), "the jitter spreads over the whole range");
    }

    #[test]
    fn the_message_of_the_server_is_its_error_message_or_its_text() {
        assert_eq!(server_message(r#"{"error":{"type":"authentication_error","message":"Invalid credential"}}"#), "Invalid credential");
        assert_eq!(server_message(r#"{"error":{"message":"nobody/x is not a valid model ID","code":400},"user_id":"u"}"#), "nobody/x is not a valid model ID");
        assert_eq!(server_message("  upstream down \n"), "upstream down");
        assert_eq!(server_message(r#"{"error":"plain"}"#), r#"{"error":"plain"}"#);
        assert_eq!(server_message(&"x".repeat(600)).len(), 500);
    }
}
