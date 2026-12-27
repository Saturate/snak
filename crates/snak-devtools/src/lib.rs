//! `snak-devtools`: an MCP server over stdio for agents working on Snak.
//! It finds debug builds started with `--features devtools` from their
//! discovery files and calls their loopback endpoint. It reads no Teams data
//! itself; `snak-mcp` does that. See docs/decisions/0002-devtools-endpoint.md.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

const CALL_TIMEOUT: Duration = Duration::from_secs(40);
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Where running instances write `<pid>.json`: `devtools` next to the log.
pub fn discovery_dir() -> Option<PathBuf> {
    Some(std::env::home_dir()?.join("Library/Logs/Snak/devtools"))
}

/// One running Snak, as its discovery file describes it.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Instance {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub demo: bool,
    pub version: String,
}

impl Instance {
    /// What tools show: everything but the token.
    pub fn public(&self) -> Value {
        json!({ "pid": self.pid, "port": self.port, "demo": self.demo, "version": self.version })
    }
}

/// Every discovery file in `dir` that parses, lowest pid first.
pub fn instances_in(dir: &Path) -> Vec<Instance> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<Instance> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok())
        .collect();
    found.sort_by_key(|i| i.pid);
    found
}

/// The instance a tool call means: the given pid, or the only one running.
pub fn pick(instances: &[Instance], pid: Option<u32>) -> Result<&Instance, String> {
    match pid {
        Some(pid) => instances
            .iter()
            .find(|i| i.pid == pid)
            .ok_or_else(|| format!("no running Snak with pid {pid}")),
        None => match instances {
            [] => Err(
                "no running Snak with devtools; start one with `cargo run -p snak-app --features devtools -- --demo`"
                    .into(),
            ),
            [only] => Ok(only),
            many => Err(format!(
                "several Snaks are running ({}); pass pid",
                many.iter()
                    .map(|i| i.pid.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        },
    }
}

/// The request bytes for one endpoint command.
pub fn request_bytes(command: &str, token: &str, body: &Value) -> Vec<u8> {
    let body = body.to_string();
    format!(
        "POST /v1/{command} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// The header the endpoint names its process in.
const PID_HEADER: &str = "x-snak-pid";

/// The pid the endpoint named, and its `result` or its `error` with the status.
pub fn parse_response(raw: &[u8]) -> Result<(Option<u32>, Result<Value, String>), String> {
    let text = std::str::from_utf8(raw).map_err(|_| "response is not UTF-8".to_string())?;
    let (head, body) = text.split_once("\r\n\r\n").ok_or("response has no head")?;
    let status: u16 = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("response has no status")?;
    let pid = head.split("\r\n").skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim().eq_ignore_ascii_case(PID_HEADER))
            .then(|| value.trim().parse().ok())
            .flatten()
    });
    let body: Value = serde_json::from_str(body).map_err(|_| "response is not JSON".to_string())?;
    let outcome = if status == 200 {
        Ok(body.get("result").cloned().unwrap_or(Value::Null))
    } else {
        let message = body.get("error").and_then(Value::as_str).unwrap_or("error");
        Err(format!("{status}: {message}"))
    };
    Ok((pid, outcome))
}

/// The answer, once the process behind the port is the one the discovery
/// file names; a stale file's port may belong to something else by now.
pub fn check_pid(
    instance: &Instance,
    parsed: (Option<u32>, Result<Value, String>),
) -> Result<Value, String> {
    match parsed {
        (Some(pid), outcome) if pid == instance.pid => outcome,
        (pid, _) => Err(format!(
            "port {} answered as pid {}, not {}; the discovery file is stale",
            instance.port,
            pid.map_or("unknown".to_string(), |p| p.to_string()),
            instance.pid
        )),
    }
}

/// The only file `screenshot` reads: `<pid>-screenshot.png` inside `dir`,
/// and only when the path the endpoint named resolves to that same file.
pub fn screenshot_path(dir: &Path, pid: u32, named: &str) -> Result<PathBuf, String> {
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("no discovery folder: {e}"))?;
    let expected = dir
        .join(format!("{pid}-screenshot.png"))
        .canonicalize()
        .map_err(|e| format!("no screenshot: {e}"))?;
    let named = Path::new(named)
        .canonicalize()
        .map_err(|e| format!("no screenshot at the path Snak named: {e}"))?;
    if named != expected || !expected.starts_with(&dir) {
        return Err("Snak named a screenshot outside the discovery folder".into());
    }
    Ok(expected)
}

/// Sends one command to an instance and waits for its answer.
pub async fn call(instance: &Instance, command: &str, body: Value) -> Result<Value, String> {
    let exchange = async {
        let mut stream = TcpStream::connect(("127.0.0.1", instance.port))
            .await
            .map_err(|e| format!("cannot reach Snak (pid {}): {e}", instance.pid))?;
        stream
            .write_all(&request_bytes(command, &instance.token, &body))
            .await
            .map_err(|e| e.to_string())?;
        let mut raw = Vec::new();
        (&mut stream)
            .take(MAX_RESPONSE_BYTES as u64)
            .read_to_end(&mut raw)
            .await
            .map_err(|e| e.to_string())?;
        check_pid(instance, parse_response(&raw)?)
    };
    tokio::time::timeout(CALL_TIMEOUT, exchange)
        .await
        .map_err(|_| "Snak didn't answer in time".to_string())?
}

/// Standard base64 with padding, for image content.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Whether `ps -o comm=` output names the Snak binary.
pub fn is_snak_command(comm: &str) -> bool {
    comm.trim().rsplit('/').next() == Some("snak")
}

/// Whether this pid still runs Snak, not just any process that reused it.
async fn alive(pid: u32) -> bool {
    tokio::task::spawn_blocking(move || {
        std::process::Command::new("ps")
            .args(["-o", "comm=", "-p"])
            .arg(pid.to_string())
            .stderr(std::process::Stdio::null())
            .output()
            .is_ok_and(|out| {
                out.status.success() && is_snak_command(&String::from_utf8_lossy(&out.stdout))
            })
    })
    .await
    .unwrap_or(false)
}

struct Devtools {
    dir: PathBuf,
}

#[derive(Deserialize, JsonSchema)]
struct InstanceParams {
    /// The Snak to talk to, from list_instances; optional when only one runs.
    #[serde(default)]
    #[schemars(with = "u32")]
    pid: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct TailParams {
    #[serde(default)]
    #[schemars(with = "u32")]
    pid: Option<u32>,
    /// How many of the newest log lines, at most 2000.
    #[serde(default = "default_lines")]
    #[schemars(range(min = 1, max = 2000))]
    lines: u32,
}

fn default_lines() -> u32 {
    100
}

#[derive(Deserialize, JsonSchema)]
struct DispatchParams {
    #[serde(default)]
    #[schemars(with = "u32")]
    pid: Option<u32>,
    /// One name from list_actions, such as command_palette or open_conversation.
    action: String,
    /// The conversation id for open_conversation, from app_state or view_tree.
    #[serde(default)]
    #[schemars(with = "String")]
    conversation_id: Option<String>,
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

#[tool_handler]
impl ServerHandler for Devtools {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            concat!(
                "See and drive a running debug build of Snak, the Teams client. Start one",
                " with `cargo run -p snak-app --features devtools -- --demo`; list_instances",
                " shows what runs. app_state and view_tree describe the UI, screenshot",
                " captures the window (it brings Snak to the front), tail_log reads the",
                " log, and dispatch_action runs one of the actions list_actions names.",
                " screenshot and dispatch_action work in the demo workspace only; a Snak",
                " on a real account is read-only and shows no text.",
                " Pass pid when more than one Snak runs."
            ),
        )
    }
}

#[tool_router]
impl Devtools {
    /// The instances still running; files a killed Snak left behind go.
    async fn live(&self) -> Vec<Instance> {
        let mut live = Vec::new();
        for instance in instances_in(&self.dir) {
            if alive(instance.pid).await {
                live.push(instance);
            } else {
                let _ = std::fs::remove_file(self.dir.join(format!("{}.json", instance.pid)));
                let _ =
                    std::fs::remove_file(self.dir.join(format!("{}-screenshot.png", instance.pid)));
            }
        }
        live
    }

    async fn instance(&self, pid: Option<u32>) -> Result<Instance, String> {
        pick(&self.live().await, pid).cloned()
    }

    async fn call_json(
        &self,
        pid: Option<u32>,
        command: &str,
        body: Value,
    ) -> Result<String, String> {
        let instance = self.instance(pid).await?;
        call(&instance, command, body).await.map(|v| pretty(&v))
    }

    #[tool(
        description = "Running Snak debug builds with the devtools endpoint: pid, port, version and whether each runs the demo workspace.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_instances(&self) -> Result<String, String> {
        let out: Vec<Value> = self.live().await.iter().map(Instance::public).collect();
        Ok(pretty(&json!({ "instances": out })))
    }

    #[tool(
        description = "The app's state: screen, main view, selected conversation, open panels, focus, unread counts and window size. Titles and names appear only in the demo workspace.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn app_state(&self, params: Parameters<InstanceParams>) -> Result<String, String> {
        self.call_json(params.0.pid, "app_state", json!({})).await
    }

    #[tool(
        description = "A tree of what the window shows, built from Snak's own state (GPUI exposes no element tree): title bar, sidebar rows, main view, side panel, dialogs.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn view_tree(&self, params: Parameters<InstanceParams>) -> Result<String, String> {
        self.call_json(params.0.pid, "view_tree", json!({})).await
    }

    #[tool(
        description = "A PNG of Snak's window. Demo workspace only. Brings Snak to the front first, since it only draws while focused. macOS only.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn screenshot(
        &self,
        params: Parameters<InstanceParams>,
    ) -> Result<CallToolResult, String> {
        let instance = self.instance(params.0.pid).await?;
        let shot = call(&instance, "screenshot", json!({})).await?;
        let named = shot
            .get("path")
            .and_then(Value::as_str)
            .ok_or("Snak returned no screenshot path")?;
        let path = screenshot_path(&self.dir, instance.pid, named)?;
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| format!("cannot read the screenshot: {e}"))?;
        Ok(CallToolResult::success(vec![
            ContentBlock::image(base64(&bytes), "image/png"),
            ContentBlock::text(path.display().to_string()),
        ]))
    }

    #[tool(
        description = "The newest lines of Snak's log file. The log holds no tokens or message text by design.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn tail_log(&self, params: Parameters<TailParams>) -> Result<String, String> {
        let lines = params.0.lines.clamp(1, 2000);
        self.call_json(params.0.pid, "tail_log", json!({ "lines": lines }))
            .await
    }

    #[tool(
        description = "The actions dispatch_action accepts, with what each does; `available` is false on a real account, where none run.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_actions(&self, params: Parameters<InstanceParams>) -> Result<String, String> {
        self.call_json(params.0.pid, "actions", json!({})).await
    }

    #[tool(
        description = "Run one allow-listed UI action in Snak, as its key binding would: open the palette, switch views, open a conversation by id. Demo workspace only; refused on a real account. Nothing on the list sends, edits, signs out or quits.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn dispatch_action(&self, params: Parameters<DispatchParams>) -> Result<String, String> {
        let DispatchParams {
            pid,
            action,
            conversation_id,
        } = params.0;
        let mut body = json!({ "action": action });
        if let Some(id) = conversation_id {
            body["conversation_id"] = json!(id);
        }
        self.call_json(pid, "dispatch_action", body).await
    }
}

/// Serves MCP over stdio until the client closes it.
pub fn run() -> Result<(), String> {
    let dir = discovery_dir().ok_or("no home folder")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        let running = Devtools { dir }
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| e.to_string())?;
        running.waiting().await.map_err(|e| e.to_string())?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(pid: u32) -> Instance {
        Instance {
            pid,
            port: 1,
            token: "t".into(),
            demo: true,
            version: "0".into(),
        }
    }

    #[test]
    fn base64_matches_the_rfc_vectors() {
        let cases = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (input, expected) in cases {
            assert_eq!(base64(input.as_bytes()), expected);
        }
    }

    #[test]
    fn picking_needs_a_pid_only_when_several_run() {
        assert!(pick(&[], None).is_err());
        assert_eq!(pick(&[instance(7)], None).map(|i| i.pid), Ok(7));
        let two = [instance(7), instance(9)];
        assert!(pick(&two, None).is_err_and(|e| e.contains("7, 9")));
        assert_eq!(pick(&two, Some(9)).map(|i| i.pid), Ok(9));
        assert!(pick(&two, Some(8)).is_err());
    }

    #[test]
    fn the_token_stays_out_of_what_tools_show() {
        let shown = instance(7).public().to_string();
        assert!(!shown.contains("token"));
    }

    #[test]
    fn responses_give_the_result_or_the_error() {
        let ok = b"HTTP/1.1 200 OK\r\nX-Snak-Pid: 7\r\n\r\n{\"result\":{\"a\":1}}";
        assert_eq!(parse_response(ok), Ok((Some(7), Ok(json!({ "a": 1 })))));
        let refused =
            b"HTTP/1.1 401 Unauthorized\r\n\r\n{\"error\":\"missing or wrong bearer token\"}";
        assert_eq!(
            parse_response(refused),
            Ok((None, Err("401: missing or wrong bearer token".into())))
        );
        assert!(parse_response(b"garbage").is_err());
    }

    #[test]
    fn an_answer_from_another_pid_is_refused() {
        let snak = instance(7);
        assert_eq!(check_pid(&snak, (Some(7), Ok(json!(1)))), Ok(json!(1)));
        assert!(check_pid(&snak, (Some(8), Ok(json!(1)))).is_err_and(|e| e.contains("stale")));
        assert!(check_pid(&snak, (None, Ok(json!(1)))).is_err());
    }

    #[test]
    fn only_the_snak_binary_counts_as_alive() {
        assert!(is_snak_command("snak\n"));
        assert!(is_snak_command("/path/to/Snak.app/Contents/MacOS/snak"));
        assert!(!is_snak_command("snak-devtools"));
        assert!(!is_snak_command("bash"));
        assert!(!is_snak_command(""));
    }

    #[test]
    fn screenshots_are_read_only_from_the_discovery_folder() {
        let dir = std::env::temp_dir().join(format!("snak-devtools-shot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let shot = dir.join("7-screenshot.png");
        std::fs::write(&shot, b"png").expect("write");
        let other = dir.join("8-screenshot.png");
        std::fs::write(&other, b"png").expect("write");
        let ok = screenshot_path(&dir, 7, &shot.display().to_string()).expect("allowed");
        assert_eq!(ok, shot.canonicalize().expect("canonical"));
        assert!(screenshot_path(&dir, 7, &other.display().to_string()).is_err());
        assert!(screenshot_path(&dir, 7, "/etc/passwd").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn discovery_files_are_read_and_others_skipped() {
        let dir = std::env::temp_dir().join(format!("snak-devtools-mcp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("12.json"),
            r#"{"pid":12,"port":4000,"token":"x","demo":true,"version":"0.3.0"}"#,
        )
        .expect("write");
        std::fs::write(dir.join("broken.json"), "{").expect("write");
        std::fs::write(dir.join("window.swift"), "import Foundation").expect("write");
        let found = instances_in(&dir);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].port, 4000);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_call_sends_the_bearer_token_and_reads_the_result() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.expect("read");
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"result":{"screen":"main"}}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nX-Snak-Pid: 1\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.expect("write");
            request
        });
        let target = Instance {
            port,
            token: "sekrit".into(),
            ..instance(1)
        };
        let result = call(&target, "app_state", json!({})).await;
        assert_eq!(result, Ok(json!({ "screen": "main" })));
        let request = server.await.expect("server");
        assert!(request.starts_with("POST /v1/app_state HTTP/1.1\r\n"));
        assert!(request.contains("Authorization: Bearer sekrit\r\n"));
    }
}
