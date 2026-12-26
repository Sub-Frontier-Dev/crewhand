//! Helpers that the tests of the crate and of `tests/` share. It owns the script that a test writes
//! and then runs, the temporary folder of a test, and the scripted HTTP server.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Write `text` as an executable script at `path`. A child process writes the file, so this
/// process never holds a handle of it open for writing. Tests run in threads, and a thread that
/// forks copies each open handle into its child until the child starts its program. A script
/// that such a child holds open for writing cannot start ("Text file busy").
pub(crate) fn script(path: &Path, text: &str) {
    let mut tee = Command::new("tee").arg(path).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().expect("tee starts");
    tee.stdin.take().expect("tee has a piped input").write_all(text.as_bytes()).expect("tee takes the text");
    assert!(tee.wait().expect("tee ends").success(), "tee could not write {}", path.display());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("the script becomes executable");
}

/// A new folder of one test, by its real path. It goes when the test ends, also when the test fails.
pub(crate) struct Folder(PathBuf);

impl Folder {
    pub(crate) fn new() -> Folder {
        Folder::named(&std::env::temp_dir(), "test")
    }

    pub(crate) fn named(base: &Path, name: &str) -> Folder {
        let path = base.join(format!("crewhand-{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&path).expect("the folder of the test is made");
        Folder(path.canonicalize().expect("the folder of the test has a real path"))
    }
}

impl std::ops::Deref for Folder {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl AsRef<Path> for Folder {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        // A test can remove its folder itself, and a panic here would hide the failure of the test.
        std::fs::remove_dir_all(&self.0).ok();
    }
}

pub(crate) struct Request {
    /// The request line and the header lines, in lower case.
    pub head: String,
    /// Null for a body that is not JSON.
    pub body: Value,
}

/// What a scripted server does with one request.
pub(crate) enum Response {
    /// Send this and close the connection. An empty text closes it without an answer.
    Send(String),
    Late(Duration, String),
    /// Send this and keep the connection open without another byte.
    Hold(String),
}

/// A server on a free port of this computer that answers each request with what `answer` gives. The
/// result is its address, without a slash at the end.
pub(crate) async fn serve(answer: impl Fn(Request) -> Response + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let url = format!("http://{}", listener.local_addr().expect("the port has an address"));
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(converse(socket, answer.clone()));
        }
    });
    url
}

async fn converse(mut socket: TcpStream, answer: Arc<impl Fn(Request) -> Response>) {
    let Some(request) = read_request(&mut socket).await else { return };
    let (text, hold) = match answer(request) {
        Response::Send(text) => (text, false),
        Response::Late(wait, text) => {
            tokio::time::sleep(wait).await;
            (text, false)
        }
        Response::Hold(text) => (text, true),
    };
    // A client that closed the connection first is no error.
    socket.write_all(text.as_bytes()).await.ok();
    if hold {
        std::future::pending::<()>().await;
    }
    socket.shutdown().await.ok();
}

/// None when the client closes the connection before its request is whole.
async fn read_request(socket: &mut TcpStream) -> Option<Request> {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = socket.read(&mut buffer).await.ok().filter(|n| *n > 0)?;
        raw.extend_from_slice(buffer.get(..n)?);
        let text = String::from_utf8_lossy(&raw);
        if let Some((head, rest)) = text.split_once("\r\n\r\n") {
            let head = head.to_lowercase();
            let length = head.lines().find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok()).unwrap_or(0);
            if let Some(body) = rest.get(..length) {
                return Some(Request { body: serde_json::from_str(body).unwrap_or(Value::Null), head });
            }
        }
    }
}

/// The text of an HTTP answer. Each line of `headers` ends in `\r\n`.
pub(crate) fn http(status: &str, kind: &str, headers: &str, body: &str) -> String {
    format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
}

/// The answer of a model server as a stream of these chunks.
pub(crate) fn stream(chunks: &[Value]) -> String {
    let events: String = chunks.iter().map(|chunk| format!("data: {chunk}\n\n")).collect();
    http("200 OK", "text/event-stream", "", &format!("{events}data: [DONE]\n\n"))
}

/// The tool calls of an answer, each as its name and its arguments, with the ids `<id>0`, `<id>1`.
pub(crate) fn tool_calls(id: &str, calls: impl IntoIterator<Item = (String, String)>) -> Value {
    let call =
        |(i, (name, arguments)): (usize, (String, String))| json!({"index": i, "id": format!("{id}{i}"), "type": "function", "function": {"name": name, "arguments": arguments}});
    calls.into_iter().enumerate().map(call).collect()
}

/// The results of tools in a request, in their order.
pub(crate) fn tool_texts(body: &Value) -> Vec<String> {
    body["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap().to_string()).collect()
}
