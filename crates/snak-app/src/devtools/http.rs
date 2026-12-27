//! The endpoint's wire protocol: one HTTP/1.1 request per connection,
//! `POST /v1/<command>` with a JSON body and `Authorization: Bearer <token>`,
//! answered with JSON and the connection closed.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use super::actions::{ALLOWED, AppAction};

pub const MAX_HEAD_BYTES: usize = 8 * 1024;
pub const MAX_BODY_BYTES: usize = 64 * 1024;
pub const MAX_LOG_LINES: usize = 2_000;
const DEFAULT_LOG_LINES: usize = 100;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const APP_TIMEOUT: Duration = Duration::from_secs(30);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 16;
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// The header every answer carries, so a client can tell the port still
/// belongs to the process its discovery file names.
pub const PID_HEADER: &str = "X-Snak-Pid";

/// Work only the GPUI thread can do.
#[derive(Debug, PartialEq, Eq)]
pub enum AppCommand {
    AppState,
    ViewTree,
    Screenshot,
    Dispatch(AppAction),
}

pub struct AppRequest {
    pub command: AppCommand,
    pub reply: oneshot::Sender<Result<Value, AppError>>,
}

/// Why the app couldn't do a command, with the HTTP status to answer.
#[derive(Debug, PartialEq, Eq)]
pub struct AppError {
    pub status: u16,
    pub message: String,
}

impl AppError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl From<String> for AppError {
    fn from(message: String) -> Self {
        Self::new(500, message)
    }
}

/// What a connection needs to answer: the token, the way to the GPUI thread,
/// the log to tail, and whether this is the demo workspace. Outside the demo
/// the endpoint only reads, and never text.
pub struct Endpoint {
    pub token: String,
    pub pid: u32,
    pub demo: bool,
    pub app: mpsc::Sender<AppRequest>,
    pub log: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Head {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    pub origin: bool,
    pub content_length: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct HttpError {
    pub status: u16,
    pub message: &'static str,
}

impl HttpError {
    const fn new(status: u16, message: &'static str) -> Self {
        Self { status, message }
    }
}

/// Where the head ends, counting the blank line, once it has arrived.
pub fn head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

pub fn parse_head(head: &[u8]) -> Result<Head, HttpError> {
    let text = std::str::from_utf8(head).map_err(|_| HttpError::new(400, "head is not UTF-8"))?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let (Some(method), Some(path), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpError::new(400, "malformed request line"));
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(HttpError::new(505, "only HTTP/1.1"));
    }
    let mut head = Head {
        method: method.to_string(),
        path: path.to_string(),
        authorization: None,
        origin: false,
        content_length: 0,
    };
    for line in lines.take_while(|l| !l.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            return Err(HttpError::new(400, "malformed header"));
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "authorization" => head.authorization = Some(value.to_string()),
            "origin" => head.origin = true,
            "content-length" => {
                head.content_length = value
                    .parse()
                    .map_err(|_| HttpError::new(400, "bad content-length"))?;
            }
            "transfer-encoding" => {
                return Err(HttpError::new(501, "send a content-length, not chunks"));
            }
            _ => {}
        }
    }
    if head.content_length > MAX_BODY_BYTES {
        return Err(HttpError::new(413, "body too large"));
    }
    Ok(head)
}

/// Compares every byte whatever the first difference, so the time taken
/// says nothing about how much of a guess was right.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn authorized(authorization: Option<&str>, token: &str) -> bool {
    let Some(given) = authorization.and_then(|v| v.strip_prefix("Bearer ")) else {
        return false;
    };
    constant_time_eq(given.trim().as_bytes(), token.as_bytes())
}

/// A request that passed auth, as the endpoint routes it.
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    App(AppCommand),
    TailLog(usize),
    Actions,
}

/// Routes an authorized request. Outside the demo only reading commands
/// pass: dispatching marks chats read and rewrites prefs, and a screenshot
/// shows message text and names.
pub fn route(head: &Head, body: &[u8], demo: bool) -> Result<Route, (u16, String)> {
    let Some(command) = head.path.strip_prefix("/v1/") else {
        return Err((404, "unknown path".into()));
    };
    if head.method != "POST" {
        return Err((405, "use POST".into()));
    }
    let body: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(body).map_err(|_| (400, "body is not JSON".to_string()))?
    };
    let text = |key: &str| body.get(key).and_then(Value::as_str);
    if !demo && matches!(command, "screenshot" | "dispatch_action") {
        return Err((
            403,
            format!(
                "{command} runs in the demo workspace only; with a real account the endpoint is read-only"
            ),
        ));
    }
    Ok(match command {
        "app_state" => Route::App(AppCommand::AppState),
        "view_tree" => Route::App(AppCommand::ViewTree),
        "screenshot" => Route::App(AppCommand::Screenshot),
        "actions" => Route::Actions,
        "tail_log" => {
            let lines = body
                .get("lines")
                .and_then(Value::as_u64)
                .map_or(DEFAULT_LOG_LINES, |n| {
                    usize::try_from(n).unwrap_or(MAX_LOG_LINES)
                });
            Route::TailLog(lines.clamp(1, MAX_LOG_LINES))
        }
        "dispatch_action" => {
            let name = text("action").ok_or((400, "needs an action".to_string()))?;
            let action = AppAction::parse(name, text("conversation_id"))
                .map_err(|e| (403, e.to_string()))?;
            Route::App(AppCommand::Dispatch(action))
        }
        _ => return Err((404, "unknown command".into())),
    })
}

/// The last `lines` lines of `text`.
pub fn tail(text: &str, lines: usize) -> Vec<&str> {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].to_vec()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "Internal Server Error",
    }
}

pub fn response(status: u16, body: &Value, pid: u32) -> Vec<u8> {
    let body = body.to_string();
    format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{PID_HEADER}: {pid}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        reason(status),
        body.len()
    )
    .into_bytes()
}

fn error(status: u16, message: impl Into<String>, pid: u32) -> Vec<u8> {
    response(status, &json!({ "error": message.into() }), pid)
}

/// Accepts connections until the listener fails; each gets its own task.
/// At most [`MAX_CONNECTIONS`] are answered at once; an accept error, such
/// as running out of file descriptors, waits a moment instead of spinning.
pub async fn serve(listener: TcpListener, endpoint: Arc<Endpoint>) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => {
                tokio::time::sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        if !peer.ip().is_loopback() {
            continue;
        }
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            let _ = answer_in_time(stream, &endpoint).await;
            drop(slot);
        });
    }
}

async fn answer_in_time(mut stream: TcpStream, endpoint: &Endpoint) -> std::io::Result<()> {
    let pid = endpoint.pid;
    let bytes = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok((head, body))) => answer(head, body, endpoint).await,
        Ok(Err(e)) => error(e.status, e.message, pid),
        Err(_) => error(408, "request took too long", pid),
    };
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(&bytes).await?;
        stream.shutdown().await
    })
    .await
    .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    drain(&mut stream).await;
    Ok(())
}

/// Reads what the client still sends after an early answer, so closing with
/// unread bytes doesn't reset the connection before the answer arrives.
async fn drain(stream: &mut TcpStream) {
    let mut chunk = [0u8; 4096];
    let mut left = MAX_BODY_BYTES;
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        while left > 0 {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => left = left.saturating_sub(n),
            }
        }
    })
    .await;
}

async fn read_request(stream: &mut TcpStream) -> Result<(Head, Vec<u8>), HttpError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(end) = head_end(&buf) {
            break end;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(HttpError::new(413, "head too large"));
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| HttpError::new(400, "read failed"))?;
        if n == 0 {
            return Err(HttpError::new(400, "connection closed mid-request"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    if end > MAX_HEAD_BYTES {
        return Err(HttpError::new(413, "head too large"));
    }
    let head = parse_head(&buf[..end])?;
    let mut body = buf.split_off(end);
    if body.len() > head.content_length {
        return Err(HttpError::new(400, "body longer than content-length"));
    }
    while body.len() < head.content_length {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| HttpError::new(400, "read failed"))?;
        if n == 0 {
            return Err(HttpError::new(400, "connection closed mid-body"));
        }
        body.extend_from_slice(&chunk[..n]);
        if body.len() > head.content_length {
            return Err(HttpError::new(400, "body longer than content-length"));
        }
    }
    Ok((head, body))
}

async fn answer(head: Head, body: Vec<u8>, endpoint: &Endpoint) -> Vec<u8> {
    let pid = endpoint.pid;
    if head.origin {
        return error(403, "browser requests are refused", pid);
    }
    if !authorized(head.authorization.as_deref(), &endpoint.token) {
        return error(401, "missing or wrong bearer token", pid);
    }
    let route = match route(&head, &body, endpoint.demo) {
        Ok(route) => route,
        Err((status, message)) => return error(status, message, pid),
    };
    match route {
        Route::Actions => {
            let actions: Vec<Value> = ALLOWED
                .iter()
                .map(|(name, about)| json!({ "name": name, "description": about }))
                .collect();
            response(
                200,
                &json!({ "result": { "actions": actions, "available": endpoint.demo } }),
                pid,
            )
        }
        Route::TailLog(lines) => match tail_log(endpoint.log.clone(), lines).await {
            Ok(result) => response(200, &json!({ "result": result }), pid),
            Err(message) => error(500, message, pid),
        },
        Route::App(command) => {
            let deadline = tokio::time::Instant::now() + APP_TIMEOUT;
            let (reply, answer) = oneshot::channel();
            match tokio::time::timeout_at(
                deadline,
                endpoint.app.send(AppRequest { command, reply }),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return error(503, "the app stopped listening", pid),
                Err(_) => return error(504, "the app is busy", pid),
            }
            match tokio::time::timeout_at(deadline, answer).await {
                Ok(Ok(Ok(result))) => response(200, &json!({ "result": result }), pid),
                Ok(Ok(Err(e))) => error(e.status, e.message, pid),
                Ok(Err(_)) => error(503, "the app dropped the request", pid),
                Err(_) => error(504, "the app didn't answer in time", pid),
            }
        }
    }
}

async fn tail_log(log: Option<PathBuf>, lines: usize) -> Result<Value, String> {
    let Some(path) = log else {
        return Err("no log file".into());
    };
    tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(&path).map_err(|e| format!("cannot read the log: {e}"))?;
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = tail(&text, lines);
        Ok(json!({ "path": path.display().to_string(), "lines": lines }))
    })
    .await
    .map_err(|e| format!("log read stopped: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(raw: &str) -> Result<Head, HttpError> {
        parse_head(raw.as_bytes())
    }

    fn post(path: &str) -> Head {
        Head {
            method: "POST".into(),
            path: path.into(),
            authorization: None,
            origin: false,
            content_length: 0,
        }
    }

    #[test]
    fn a_request_head_parses_its_auth_origin_and_length() {
        let parsed = head(
            "POST /v1/app_state HTTP/1.1\r\nHost: 127.0.0.1\r\nauthorization: Bearer abc\r\nContent-Length: 2\r\n\r\n",
        )
        .expect("parses");
        assert_eq!(parsed.method, "POST");
        assert_eq!(parsed.path, "/v1/app_state");
        assert_eq!(parsed.authorization.as_deref(), Some("Bearer abc"));
        assert!(!parsed.origin);
        assert_eq!(parsed.content_length, 2);
        assert!(
            head("POST /v1/x HTTP/1.1\r\nOrigin: http://evil.example\r\n\r\n")
                .expect("parses")
                .origin
        );
    }

    #[test]
    fn malformed_and_oversized_heads_are_refused() {
        assert_eq!(head("GARBAGE\r\n\r\n").map_err(|e| e.status), Err(400));
        assert_eq!(
            head("POST / HTTP/2\r\n\r\n").map_err(|e| e.status),
            Err(505)
        );
        assert_eq!(
            head("POST / HTTP/1.1\r\nno colon\r\n\r\n").map_err(|e| e.status),
            Err(400)
        );
        assert_eq!(
            head("POST / HTTP/1.1\r\nContent-Length: 999999\r\n\r\n").map_err(|e| e.status),
            Err(413)
        );
        assert_eq!(
            head("POST / HTTP/1.1\r\nContent-Length: -1\r\n\r\n").map_err(|e| e.status),
            Err(400)
        );
        assert_eq!(
            head("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").map_err(|e| e.status),
            Err(501)
        );
    }

    #[test]
    fn only_the_exact_bearer_token_is_authorized() {
        let token = "0123456789abcdef";
        assert!(authorized(Some("Bearer 0123456789abcdef"), token));
        assert!(!authorized(None, token));
        assert!(!authorized(Some("0123456789abcdef"), token));
        assert!(!authorized(Some("Basic 0123456789abcdef"), token));
        assert!(!authorized(Some("Bearer 0123456789abcdeF"), token));
        assert!(!authorized(Some("Bearer 0123456789abcde"), token));
        assert!(!authorized(Some("Bearer "), token));
    }

    #[test]
    fn constant_time_eq_matches_plain_equality() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    fn route_demo(head: &Head, body: &[u8]) -> Result<Route, (u16, String)> {
        route(head, body, true)
    }

    #[test]
    fn outside_the_demo_only_reading_commands_pass() {
        for command in ["app_state", "view_tree", "tail_log", "actions"] {
            assert!(
                route(&post(&format!("/v1/{command}")), b"", false).is_ok(),
                "{command} refused"
            );
        }
        assert_eq!(
            route(&post("/v1/screenshot"), b"", false).map_err(|e| e.0),
            Err(403)
        );
        assert_eq!(
            route(
                &post("/v1/dispatch_action"),
                br#"{"action":"show_timeline"}"#,
                false
            )
            .map_err(|e| e.0),
            Err(403)
        );
    }

    #[test]
    fn commands_route_and_others_are_refused() {
        assert_eq!(
            route_demo(&post("/v1/app_state"), b""),
            Ok(Route::App(AppCommand::AppState))
        );
        assert_eq!(
            route_demo(&post("/v1/tail_log"), br#"{"lines": 5}"#),
            Ok(Route::TailLog(5))
        );
        assert_eq!(
            route_demo(&post("/v1/tail_log"), br#"{"lines": 99999999}"#),
            Ok(Route::TailLog(MAX_LOG_LINES))
        );
        assert_eq!(
            route_demo(
                &post("/v1/dispatch_action"),
                br#"{"action":"show_timeline"}"#
            ),
            Ok(Route::App(AppCommand::Dispatch(AppAction::ShowTimeline)))
        );
        assert_eq!(
            route_demo(&post("/v1/dispatch_action"), br#"{"action":"quit"}"#).map_err(|e| e.0),
            Err(403)
        );
        assert_eq!(
            route_demo(&post("/v1/nope"), b"").map_err(|e| e.0),
            Err(404)
        );
        assert_eq!(route_demo(&post("/"), b"").map_err(|e| e.0), Err(404));
        assert_eq!(
            route_demo(&post("/v1/app_state"), b"{not json").map_err(|e| e.0),
            Err(400)
        );
        let mut get = post("/v1/app_state");
        get.method = "GET".into();
        assert_eq!(route_demo(&get, b"").map_err(|e| e.0), Err(405));
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\nb\nc\n", 2), vec!["b", "c"]);
        assert_eq!(tail("a\nb", 10), vec!["a", "b"]);
        assert!(tail("", 3).is_empty());
    }

    mod endpoint {
        use super::super::*;

        const TOKEN: &str = "test-token-0123456789";

        const PID: u32 = 4242;

        async fn start(log: Option<PathBuf>) -> std::net::SocketAddr {
            start_as(log, true).await
        }

        async fn start_as(log: Option<PathBuf>, demo: bool) -> std::net::SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let (app, mut requests) = mpsc::channel::<AppRequest>(4);
            tokio::spawn(async move {
                while let Some(request) = requests.recv().await {
                    let answer = match request.command {
                        AppCommand::AppState => Ok(json!({ "screen": "main" })),
                        AppCommand::Dispatch(action) => Ok(json!({ "ran": format!("{action:?}") })),
                        AppCommand::Screenshot => {
                            Err(AppError::new(409, "a screenshot is already running"))
                        }
                        _ => Err(AppError::from("not in this test".to_string())),
                    };
                    let _ = request.reply.send(answer);
                }
            });
            let endpoint = Arc::new(Endpoint {
                token: TOKEN.into(),
                pid: PID,
                demo,
                app,
                log,
            });
            tokio::spawn(serve(listener, endpoint));
            addr
        }

        async fn send(addr: std::net::SocketAddr, raw: &[u8]) -> (u16, Value) {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream.write_all(raw).await.expect("write");
            let mut out = Vec::new();
            stream.read_to_end(&mut out).await.expect("read");
            let text = String::from_utf8(out).expect("utf-8");
            let status = text[9..12].parse().expect("status");
            let (head, body) = text.split_once("\r\n\r\n").expect("head");
            assert!(head.contains(&format!("{PID_HEADER}: {PID}\r\n")));
            (status, serde_json::from_str(body).expect("json body"))
        }

        fn request(command: &str, token: Option<&str>, body: &str) -> Vec<u8> {
            let auth = token
                .map(|t| format!("Authorization: Bearer {t}\r\n"))
                .unwrap_or_default();
            format!(
                "POST /v1/{command} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        }

        #[tokio::test]
        async fn answers_only_with_the_token() {
            let addr = start(None).await;
            let (status, body) = send(addr, &request("app_state", Some(TOKEN), "")).await;
            assert_eq!(status, 200);
            assert_eq!(body["result"]["screen"], "main");

            let (status, _) = send(addr, &request("app_state", None, "")).await;
            assert_eq!(status, 401);
            let (status, _) = send(addr, &request("app_state", Some("wrong"), "")).await;
            assert_eq!(status, 401);
        }

        #[tokio::test]
        async fn refuses_browsers_big_bodies_and_actions_off_the_list() {
            let addr = start(None).await;
            let with_origin = format!(
                "POST /v1/app_state HTTP/1.1\r\nOrigin: http://example.com\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
            );
            assert_eq!(send(addr, with_origin.as_bytes()).await.0, 403);

            let big = format!(
                "POST /v1/app_state HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: {}\r\n\r\n",
                MAX_BODY_BYTES + 1
            );
            assert_eq!(send(addr, big.as_bytes()).await.0, 413);

            let mut huge_head = b"POST /v1/app_state HTTP/1.1\r\nX: ".to_vec();
            huge_head.extend(std::iter::repeat_n(b'a', MAX_HEAD_BYTES * 2));
            huge_head.extend_from_slice(b"\r\n\r\n");
            assert_eq!(send(addr, &huge_head).await.0, 413);

            let (status, _) = send(
                addr,
                &request("dispatch_action", Some(TOKEN), r#"{"action":"sign_out"}"#),
            )
            .await;
            assert_eq!(status, 403);

            let (status, body) = send(
                addr,
                &request(
                    "dispatch_action",
                    Some(TOKEN),
                    r#"{"action":"open_conversation","conversation_id":"dm-maja"}"#,
                ),
            )
            .await;
            assert_eq!(status, 200);
            assert!(
                body["result"]["ran"]
                    .as_str()
                    .is_some_and(|s| s.contains("dm-maja"))
            );
        }

        #[tokio::test]
        async fn the_app_s_status_reaches_the_client() {
            let addr = start(None).await;
            let (status, body) = send(addr, &request("screenshot", Some(TOKEN), "")).await;
            assert_eq!(status, 409);
            assert_eq!(body["error"], "a screenshot is already running");
        }

        #[tokio::test]
        async fn a_real_account_gets_a_read_only_endpoint() {
            let addr = start_as(None, false).await;
            assert_eq!(
                send(addr, &request("app_state", Some(TOKEN), "")).await.0,
                200
            );
            assert_eq!(
                send(addr, &request("screenshot", Some(TOKEN), "")).await.0,
                403
            );
            let (status, _) = send(
                addr,
                &request(
                    "dispatch_action",
                    Some(TOKEN),
                    r#"{"action":"open_conversation","conversation_id":"dm-maja"}"#,
                ),
            )
            .await;
            assert_eq!(status, 403);
            let (_, body) = send(addr, &request("actions", Some(TOKEN), "")).await;
            assert_eq!(body["result"]["available"], false);
        }

        #[tokio::test]
        async fn tails_the_log_and_lists_actions() {
            let dir =
                std::env::temp_dir().join(format!("snak-devtools-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("dir");
            let log = dir.join("snak.log");
            std::fs::write(&log, "one\ntwo\nthree\n").expect("log");
            let addr = start(Some(log)).await;

            let (status, body) =
                send(addr, &request("tail_log", Some(TOKEN), r#"{"lines":2}"#)).await;
            assert_eq!(status, 200);
            assert_eq!(body["result"]["lines"], json!(["two", "three"]));

            let (status, body) = send(addr, &request("actions", Some(TOKEN), "")).await;
            assert_eq!(status, 200);
            assert_eq!(
                body["result"]["actions"].as_array().map(Vec::len),
                Some(ALLOWED.len())
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
