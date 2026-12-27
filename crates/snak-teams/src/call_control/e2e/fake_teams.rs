// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Teams' calling service on loopback: a small HTTP/1.1 server that
//! answers the POSTs [`TeamsCalls`](crate::calls::TeamsCalls) makes once it
//! is rerouted here, and records each one for the tests to read.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::calls::REROUTED_HOST;
use crate::client::{TEST_BEARER_TOKEN, TEST_SKYPE_TOKEN};

pub(crate) const FLIGHTPROXY_HOST: &str = "api.flightproxy.teams.microsoft.com";
/// A Microsoft host other than FlightProxy, where only the Skype token goes.
pub(crate) const CONTROLLER_HOST: &str = "api.cc.skype.com";
pub(crate) const EPCONV_PATH: &str = "/api/v2/epconv";
pub(crate) const CONVERSATION_PATH: &str = "/conv/c1";
pub(crate) const LEAVE_PATH: &str = "/conv/c1/leave";
const RELAY_TOKEN_PATH: &str = "/api/v2/ep/relay/token";
const WAIT: Duration = Duration::from_secs(5);

/// A link on FlightProxy, as Teams hands them out.
pub(crate) fn flightproxy(path: &str) -> String {
    format!("https://{FLIGHTPROXY_HOST}{path}")
}

pub(crate) fn controller(path: &str) -> String {
    format!("https://{CONTROLLER_HOST}{path}")
}

/// Where the conversation joined while attaching to `call` takes our mute
/// state.
pub(crate) fn endpoint_state_path(call: &str) -> String {
    format!("/conv/{call}/updateEndpointState")
}

/// The tenant's service map, pointing `epconv` at FlightProxy.
pub(crate) fn region_gtms() -> Value {
    json!({ "calling_conversationServiceUrl": flightproxy(EPCONV_PATH) })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Token {
    Bearer,
    Skype,
    None,
    /// A token header whose value isn't the test client's token.
    Unexpected,
}

/// One POST as the server saw it.
#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    /// The host the request was meant for before it was rerouted here.
    pub(crate) host: String,
    pub(crate) token: Token,
    /// Every header name, lowercased.
    pub(crate) headers: BTreeSet<String>,
    /// Header values by lowercased name, tokens left out.
    pub(crate) header_values: BTreeMap<String, String>,
    pub(crate) content_type: Option<String>,
    pub(crate) body: Value,
    /// When the server read it.
    pub(crate) at: Instant,
}

impl Request {
    /// The SDP in the body at `pointer`.
    pub(crate) fn sdp(&self, pointer: &str) -> String {
        self.body
            .pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{} carries no SDP at {pointer}", self.path))
            .to_string()
    }

    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.header_values.get(name).map(String::as_str)
    }

    pub(crate) fn link(&self, pointer: &str) -> String {
        self.body
            .pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{} carries no link at {pointer}", self.path))
            .to_string()
    }
}

/// One answer the service gives, once, to `method` on `path`.
#[derive(Debug, Clone)]
pub(crate) struct Scripted {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) status: u16,
    /// `Null` answers with an empty body.
    pub(crate) body: Value,
    /// How long the service sits on the request before answering.
    pub(crate) stall: Duration,
}

/// How the service answers where Teams' answers differ between calls.
#[derive(Debug, Clone, Default)]
pub(crate) struct Service {
    /// The `epconv` answer carries a link to leave the conversation.
    pub(crate) leave: bool,
    /// Answers taken first, each once, before the built-in ones.
    pub(crate) script: Arc<Mutex<Vec<Scripted>>>,
}

pub(crate) struct FakeTeams {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    /// Requests read so far, before any was answered.
    arrived: Arc<Mutex<Vec<Request>>>,
}

impl FakeTeams {
    pub(crate) fn start() -> Self {
        Self::start_with(Service::default())
    }

    pub(crate) fn start_with(service: Service) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listen on loopback");
        let addr = listener.local_addr().expect("listener address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let arrived = Arc::new(Mutex::new(Vec::new()));
        let (log, seen) = (requests.clone(), arrived.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let (log, seen) = (log.clone(), seen.clone());
                let service = service.clone();
                std::thread::spawn(move || serve(stream, &log, &seen, &service));
            }
        });
        Self {
            addr,
            requests,
            arrived,
        }
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("request log").clone()
    }

    /// The paths posted so far, in order.
    pub(crate) fn paths(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.path).collect()
    }

    pub(crate) fn find(&self, path: &str) -> Option<Request> {
        self.requests().into_iter().find(|r| r.path == path)
    }

    /// Every POST to `path` so far, in order.
    pub(crate) fn all(&self, path: &str) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|r| r.path == path)
            .collect()
    }

    /// Waits until a request to `path` has been read, answered or not.
    pub(crate) async fn wait_arrived(&self, path: &str) {
        let started = Instant::now();
        while self.arrival(path).is_none() {
            assert!(started.elapsed() < WAIT, "nothing arrived at {path}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The first request to `path` read so far, answered or not.
    pub(crate) fn arrival(&self, path: &str) -> Option<Request> {
        self.arrived
            .lock()
            .expect("arrivals")
            .iter()
            .find(|r| r.path == path)
            .cloned()
    }

    /// Waits for the first POST to `path`.
    pub(crate) async fn wait_for(&self, path: &str) -> Request {
        let started = Instant::now();
        loop {
            if let Some(request) = self.find(path) {
                return request;
            }
            assert!(
                started.elapsed() < WAIT,
                "nothing was posted to {path}; saw {:?}",
                self.paths()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Every request carried a token, and the bearer token only ever went
    /// to FlightProxy.
    pub(crate) fn assert_tokens_stayed_put(&self) {
        self.assert_tokens_stayed_put_naming(|request| request.path.clone());
    }

    /// [`Self::assert_tokens_stayed_put`], naming a request in a failure
    /// only by what `name` makes of it, so a recorded path or host never
    /// reaches the test output.
    pub(crate) fn assert_tokens_stayed_put_naming(&self, name: impl Fn(&Request) -> String) {
        for request in self.requests() {
            let label = name(&request);
            assert!(
                request.method == "POST" || request.method == "PUT",
                "{label} was neither a POST nor a PUT"
            );
            assert!(request.token != Token::None, "{label} had no token");
            assert!(
                request.token != Token::Unexpected,
                "{label} carried a token the test client doesn't hold"
            );
            assert!(
                request.token != Token::Bearer || request.host == FLIGHTPROXY_HOST,
                "the bearer token left FlightProxy for {label}"
            );
        }
    }
}

/// What the service answers to `method` on `path`: a scripted answer
/// first, then the built-in ones.
fn respond(method: &str, path: &str, service: &Service) -> (u16, Value) {
    let mut script = service.script.lock().expect("script");
    if let Some(index) = script
        .iter()
        .position(|s| s.method == method && s.path == path)
    {
        let scripted = script.remove(index);
        drop(script);
        std::thread::sleep(scripted.stall);
        return (scripted.status, scripted.body);
    }
    drop(script);
    built_in(path, service)
}

fn built_in(path: &str, service: &Service) -> (u16, Value) {
    if path == RELAY_TOKEN_PATH {
        return (404, json!({ "message": "no relay in tests" }));
    }
    if path == EPCONV_PATH {
        let mut answer = json!({ "conversationController": flightproxy(CONVERSATION_PATH) });
        if service.leave {
            answer["links"] = json!({ "leave": flightproxy(LEAVE_PATH) });
        }
        return (201, answer);
    }
    if let Some(call) = path
        .strip_prefix("/cc/v1/forked/")
        .and_then(|p| p.strip_suffix("/attach"))
    {
        return (200, attach_answer(call));
    }
    if let Some(call) = path
        .strip_prefix("/cc/v1/incoming/")
        .and_then(|p| p.strip_suffix("/accept"))
    {
        return (
            200,
            json!({
                "callAcceptanceAcknowledgement": {
                    "links": { "callLeg": flightproxy(&format!("/cc/v1/active/{call}/leg")) },
                    "callKeepAliveInterval": 2700,
                },
            }),
        );
    }
    (200, json!({}))
}

/// What attaching to ringing `call` answers: where to accept, refuse and
/// say it rings, and the joined conversation's links.
pub(crate) fn attach_answer(call: &str) -> Value {
    let incoming = |end: &str| flightproxy(&format!("/cc/v1/incoming/{call}/{end}"));
    json!({
        "callInvitation": {
            "callModalities": ["audio"],
            "links": {
                "progress": incoming("progress"),
                "mediaAnswer": incoming("mediaAnswer"),
                "acceptance": incoming("accept"),
                "callLeg": incoming("reject"),
            },
            "mediaContent": null,
        },
        "additionalActionResponses": [{
            "name": "join",
            "output": { "links": {
                "updateEndpointState": flightproxy(&endpoint_state_path(call)),
                "updateEndpointMetadata": flightproxy(&format!("/conv/{call}/updateEndpointMetadata")),
            } },
        }],
    })
}

fn serve(
    stream: TcpStream,
    log: &Mutex<Vec<Request>>,
    arrived: &Mutex<Vec<Request>>,
    service: &Service,
) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let mut length = 0;
        let mut host = String::new();
        let mut token = Token::None;
        let mut headers = BTreeSet::new();
        let mut header_values = BTreeMap::new();
        let mut content_type = None;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            let Some((name, value)) = header.split_once(':') else {
                continue;
            };
            let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
            headers.insert(name.clone());
            if name != "authorization" && name != "x-skypetoken" {
                header_values.insert(name.clone(), value.to_string());
            }
            match name.as_str() {
                "content-length" => length = value.parse().unwrap_or(0),
                "content-type" => content_type = Some(value.to_string()),
                n if n == REROUTED_HOST => host = value.to_string(),
                "authorization" if value == format!("Bearer {TEST_BEARER_TOKEN}") => {
                    token = Token::Bearer;
                }
                "x-skypetoken" if value == TEST_SKYPE_TOKEN => token = Token::Skype,
                "authorization" | "x-skypetoken" => token = Token::Unexpected,
                _ => {}
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let path_only = path.split('?').next().unwrap_or_default().to_string();
        let request = Request {
            method,
            path: path_only,
            host,
            token,
            headers,
            header_values,
            content_type,
            body,
            at: Instant::now(),
        };
        arrived.lock().expect("arrivals").push(request.clone());
        let (status, answer) = respond(&request.method, &request.path, service);
        log.lock().expect("request log").push(Request {
            at: Instant::now(),
            ..request
        });
        let answer = if answer.is_null() {
            String::new()
        } else {
            answer.to_string()
        };
        let response = format!(
            "HTTP/1.1 {status} Fake\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{answer}",
            answer.len()
        );
        if writer.write_all(response.as_bytes()).is_err() {
            return;
        }
    }
}
