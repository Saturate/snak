// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A call as the Teams web client lived it: the call-control requests from
//! a browser HAR with the answers Teams gave, the pushes Teams sent to the
//! client's callback links (the same HAR's Trouter websocket frames) with
//! what the client replied, and the call pushes Snak's Trouter saved
//! (`pushes/*.json`, as `SNAK_CALL_DUMP` writes them; a placed call has
//! none).
//!
//! A real capture is read from [`CAPTURE_ENV`] or [`PLACED_CAPTURE_ENV`]
//! and never leaves memory. The synthetic ones under `tests/fixtures/` have
//! the real ones' structure with placeholder values: `call-capture` an
//! answered call, whose renegotiation offers carry an SDES key on audio,
//! which the real ones (DTLS only) lacked; `placed-call-capture` a sound
//! test call the web client placed and hung up.
//!
//! Everything this module reports names fields, kinds and counts, never a
//! value, so its output can be pasted into an issue.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use flate2::read::GzDecoder;
use reqwest::Url;
use serde_json::Value;

use super::fake_teams::{FLIGHTPROXY_HOST, Request, Scripted};
use crate::trouter::{EVT_ANSWERED_ELSEWHERE, EVT_CALL_ENDED, EVT_INCOMING_CALL};

pub(crate) const CAPTURE_ENV: &str = "SNAK_CALL_CAPTURE";
pub(crate) const PLACED_CAPTURE_ENV: &str = "SNAK_PLACED_CALL_CAPTURE";
/// Where every FlightProxy region lives, `api-emea.` and the like.
const FLIGHTPROXY_DOMAIN: &str = ".flightproxy.teams.microsoft.com";
const CONTENT_ENCODING: &str = "x-microsoft-skype-content-encoding";
const COMPARED_HEADER_PREFIXES: [&str; 3] = ["x-microsoft-skype-", "ms-teams-", "x-ms-"];

pub(crate) fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/call-capture")
}

pub(crate) fn placed_fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/placed-call-capture")
}

/// What a call-control request does, told from its method, path and body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    /// The `epconv` POST that places a call.
    Place,
    /// Adds the callee to a placed call's conversation.
    Add,
    Progress,
    Attach,
    EndpointState,
    Accept,
    EndpointMetadata,
    ParticipantProperties,
    /// Media channel parameters, through the media controller's proxy.
    ChannelParameters,
    Answer,
    KeepAlive,
    Leave,
    LegEnd,
    Reject,
    /// TURN credentials: not call control, and not in a web client HAR.
    RelayToken,
    Other,
}

impl Kind {
    pub(crate) const COMPARED: [Kind; 14] = [
        Kind::Place,
        Kind::Add,
        Kind::Progress,
        Kind::Attach,
        Kind::EndpointState,
        Kind::Accept,
        Kind::EndpointMetadata,
        Kind::ParticipantProperties,
        Kind::ChannelParameters,
        Kind::Answer,
        Kind::KeepAlive,
        Kind::Leave,
        Kind::LegEnd,
        Kind::Reject,
    ];

    pub(crate) fn of(method: &str, path: &str, body: &Value) -> Self {
        let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        let conversation = path.contains("/conv/");
        match (method, last) {
            ("POST", "epconv") => Kind::Place,
            ("POST", "add") if conversation => Kind::Add,
            ("POST", _) if path.contains("/mcProxy/") => Kind::ChannelParameters,
            ("POST", "progress") => Kind::Progress,
            ("POST", "attach") => Kind::Attach,
            ("POST", "accept") => Kind::Accept,
            ("POST", "answer") if path.contains("/negotiations/") => Kind::Answer,
            ("POST", "updateEndpointState") => Kind::EndpointState,
            ("POST", "leave") => Kind::Leave,
            ("POST", "reject") => Kind::Reject,
            ("POST", "token") if path.ends_with("/relay/token") => Kind::RelayToken,
            ("POST", "end") => Kind::LegEnd,
            ("PUT", _) if conversation => Kind::EndpointMetadata,
            ("POST", _) if conversation && body.get("operationId").is_some() => {
                Kind::ParticipantProperties
            }
            ("POST", _) if body.get("callParticipantUpdate").is_some() => Kind::KeepAlive,
            _ => Kind::Other,
        }
    }

    pub(crate) fn of_request(request: &Request) -> Self {
        Self::of(&request.method, &request.path, &request.body)
    }
}

/// One call-control request the web client made, and Teams' answer.
#[derive(Debug, Clone)]
pub(crate) struct Step {
    pub(crate) kind: Kind,
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: BTreeSet<String>,
    pub(crate) content_type: Option<String>,
    pub(crate) request: Value,
    pub(crate) status: u16,
    pub(crate) response: Value,
}

/// A push to one of the web client's callback links.
#[derive(Debug, Clone)]
pub(crate) struct Callback {
    /// The link's name, e.g. `call/mediaRenegotiation`.
    pub(crate) name: String,
    /// The link as Trouter relayed it, which may lack a scheme.
    pub(crate) url: String,
    /// The relayed request's headers, but how its body was encoded.
    pub(crate) headers: Value,
    pub(crate) body: Value,
    /// What the client replied with, when its reply had a body.
    pub(crate) reply: Option<Reply>,
}

/// A client's reply to a relayed request.
#[derive(Debug, Clone)]
pub(crate) struct Reply {
    /// Its header names, lowercased.
    pub(crate) headers: BTreeSet<String>,
    pub(crate) body: Value,
}

pub(crate) struct Capture {
    pub(crate) steps: Vec<Step>,
    pub(crate) callbacks: Vec<Callback>,
    /// The call pushes about the HAR's call, as Teams sent them.
    pub(crate) pushes: Vec<Value>,
}

impl Capture {
    /// Reads the one `*.har` in `dir` and `dir/pushes/*.json`. Errors
    /// name what is missing, never a value.
    pub(crate) fn load(dir: &Path) -> Result<Self, String> {
        let hars: Vec<PathBuf> = std::fs::read_dir(dir)
            .map_err(|e| format!("cannot list the capture: {}", e.kind()))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "har"))
            .collect();
        let [har] = hars.as_slice() else {
            return Err(format!(
                "expected one .har in the capture, found {}",
                hars.len()
            ));
        };
        let har: Value = read_json(har).ok_or("the .har is not JSON")?;
        let entries = har
            .pointer("/log/entries")
            .and_then(Value::as_array)
            .ok_or("the .har has no log.entries")?;
        let steps: Vec<Step> = entries.iter().filter_map(step).collect();
        let callbacks = callbacks(entries);
        let placed = steps.iter().any(|s| s.kind == Kind::Place);
        let call_id = steps
            .iter()
            .find(|s| s.kind == Kind::Attach)
            .and_then(|s| s.response.pointer("/debugContent/callId"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let call_id = match call_id {
            Some(id) => id,
            None if placed => String::new(),
            None => return Err("the .har has no attach naming its call".into()),
        };
        let pushes_dir = dir.join("pushes");
        if placed && !pushes_dir.exists() {
            return Ok(Self {
                steps,
                callbacks,
                pushes: Vec::new(),
            });
        }
        let mut files: Vec<PathBuf> = std::fs::read_dir(pushes_dir)
            .map_err(|e| format!("cannot list the pushes: {}", e.kind()))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        files.sort();
        let pushes = files
            .iter()
            .filter_map(|path| read_json(path)?.get("body").cloned())
            .filter(|body| push_call_id(body).as_deref() == Some(call_id.as_str()))
            .collect();
        Ok(Self {
            steps,
            callbacks,
            pushes,
        })
    }

    /// Teams' answers, for the fake service to give in their place.
    pub(crate) fn script(&self) -> Vec<Scripted> {
        self.steps
            .iter()
            .map(|step| Scripted {
                method: step.method.clone(),
                path: step.path.clone(),
                status: step.status,
                body: step.response.clone(),
                stall: std::time::Duration::ZERO,
            })
            .collect()
    }

    pub(crate) fn first(&self, kind: Kind) -> Option<&Step> {
        self.steps.iter().find(|s| s.kind == kind)
    }

    pub(crate) fn order(&self) -> Vec<Kind> {
        self.steps.iter().map(|s| s.kind).collect()
    }

    /// The web client accepted with video.
    pub(crate) fn accepts_video(&self) -> bool {
        self.first(Kind::Accept)
            .and_then(|s| s.request.pointer("/callAcceptance/acceptedCallModalities"))
            .and_then(Value::as_array)
            .is_some_and(|m| {
                m.iter()
                    .any(|m| m.as_str().is_some_and(|m| m.eq_ignore_ascii_case("video")))
            })
    }

    pub(crate) fn pushes_of(&self, evt: i64) -> Vec<&Value> {
        self.pushes
            .iter()
            .filter(|p| p.get("evt").and_then(Value::as_i64) == Some(evt))
            .collect()
    }

    pub(crate) fn ring(&self) -> Option<&Value> {
        self.pushes_of(EVT_INCOMING_CALL).into_iter().next()
    }

    pub(crate) fn answered_elsewhere(&self) -> Vec<&Value> {
        self.pushes_of(EVT_ANSWERED_ELSEWHERE)
    }

    pub(crate) fn ended(&self) -> Vec<&Value> {
        self.pushes_of(EVT_CALL_ENDED)
    }
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The decoded `cp` of a call push.
pub(crate) fn push_payload(body: &Value) -> Option<Value> {
    gunzip_json(body.get("cp")?.as_str()?)
}

fn push_call_id(body: &Value) -> Option<String> {
    if let Some(id) = body.get("callId").and_then(Value::as_str) {
        return Some(id.to_string());
    }
    let payload = push_payload(body)?;
    payload
        .get("correlationId")
        .or_else(|| payload.pointer("/debugContent/callId"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn gunzip_json(raw: &str) -> Option<Value> {
    let compressed = BASE64_STANDARD.decode(raw).ok()?;
    let mut json = Vec::new();
    GzDecoder::new(compressed.as_slice())
        .read_to_end(&mut json)
        .ok()?;
    serde_json::from_slice(&json).ok()
}

fn lowercase_names(headers: Option<&Value>) -> BTreeSet<String> {
    headers
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|h| h.get("name")?.as_str())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn header_value<'a>(headers: Option<&'a Value>, name: &str) -> Option<&'a str> {
    headers?
        .as_array()?
        .iter()
        .find(|h| {
            h.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })?
        .get("value")?
        .as_str()
}

fn json_text(text: Option<&Value>) -> Value {
    text.and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
        .and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or(Value::Null)
}

/// A HAR entry that is a call-control request through FlightProxy.
fn step(entry: &Value) -> Option<Step> {
    let request = entry.get("request")?;
    let method = request.get("method")?.as_str()?.to_string();
    if !matches!(method.as_str(), "POST" | "PUT" | "DELETE") {
        return None;
    }
    let url = Url::parse(request.get("url")?.as_str()?).ok()?;
    let host = url.host_str()?;
    if host != FLIGHTPROXY_HOST && !host.ends_with(FLIGHTPROXY_DOMAIN) {
        return None;
    }
    let path = url.path().to_string();
    if !(path.contains("/cc/v1/") || path.contains("/conv/") || path.ends_with("/epconv")) {
        return None;
    }
    let body = json_text(request.pointer("/postData/text"));
    let headers = request.get("headers");
    let response = entry.get("response")?;
    Some(Step {
        kind: Kind::of(&method, &path, &body),
        method,
        path,
        headers: lowercase_names(headers),
        content_type: header_value(headers, "content-type").map(str::to_string),
        request: body,
        status: u16::try_from(response.get("status")?.as_u64()?).ok()?,
        response: json_text(response.pointer("/content/text")),
    })
}

/// The replies with a body the client gave relayed requests, by request
/// id, on one websocket.
fn replies(messages: &[Value]) -> std::collections::BTreeMap<i64, Reply> {
    messages
        .iter()
        .filter(|m| m.get("type").and_then(Value::as_str) == Some("send"))
        .filter_map(|m| {
            let frame = m.get("data")?.as_str()?.strip_prefix("3:::")?;
            let frame: Value = serde_json::from_str(frame).ok()?;
            let body = serde_json::from_str(frame.get("body")?.as_str()?).ok()?;
            let headers = frame
                .get("headers")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .map(|(name, _)| name.to_ascii_lowercase())
                .collect();
            Some((frame.get("id")?.as_i64()?, Reply { headers, body }))
        })
        .collect()
}

/// Pushes Trouter delivered to the web client's `/callAgent/` links, in
/// the order they came.
fn callbacks(entries: &[Value]) -> Vec<Callback> {
    let mut found: Vec<(f64, Callback)> = entries
        .iter()
        .filter_map(|e| e.get("_webSocketMessages")?.as_array())
        .flat_map(|messages| {
            let replies = replies(messages);
            messages
                .iter()
                .filter(|m| m.get("type").and_then(Value::as_str) == Some("receive"))
                .map(move |m| (m, replies.clone()))
        })
        .filter_map(|(m, replies)| {
            let frame = m.get("data")?.as_str()?.strip_prefix("3:::")?;
            let frame: Value = serde_json::from_str(frame).ok()?;
            let url = frame.get("url")?.as_str()?;
            let (_, rest) = url.split_once("/callAgent/")?;
            let segments: Vec<&str> = rest
                .split(['?', '#'])
                .next()?
                .split('/')
                .filter(|s| !s.is_empty())
                .collect();
            let name = segments.get(2..)?.join("/");
            let gzipped = frame
                .get("headers")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .any(|(k, v)| {
                    k.eq_ignore_ascii_case(CONTENT_ENCODING)
                        && v.as_str().is_some_and(|v| v.eq_ignore_ascii_case("gzip"))
                });
            let body = match frame.get("body")? {
                Value::String(raw) if gzipped => gunzip_json(raw)?,
                Value::String(raw) => serde_json::from_str(raw).ok()?,
                other => other.clone(),
            };
            let time = m.get("time").and_then(Value::as_f64).unwrap_or(0.0);
            let reply = frame
                .get("id")
                .and_then(Value::as_i64)
                .and_then(|id| replies.get(&id).cloned());
            let headers = Value::Object(
                frame
                    .get("headers")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .filter(|(k, _)| !k.eq_ignore_ascii_case(CONTENT_ENCODING))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            );
            Some((
                time,
                Callback {
                    name,
                    url: url.to_string(),
                    headers,
                    body,
                    reply,
                },
            ))
        })
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.into_iter().map(|(_, c)| c).collect()
}

fn masked_key(key: &str) -> String {
    let token_like = key.len() >= 16
        && key.bytes().any(|b| b.is_ascii_digit())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_=+/".contains(&b));
    let id_like = key.contains(':')
        || key.contains('@')
        || token_like
        || (key.len() >= 16 && key.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        || (!key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()));
    if id_like {
        "{id}".into()
    } else {
        key.to_string()
    }
}

/// Every key path in `value`, ids in map keys masked, arrays as `[]`.
pub(crate) fn key_paths(value: &Value) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    walk_keys(value, "", &mut paths);
    paths
}

fn walk_keys(value: &Value, prefix: &str, paths: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    masked_key(key)
                } else {
                    format!("{prefix}.{}", masked_key(key))
                };
                paths.insert(path.clone());
                walk_keys(child, &path, paths);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk_keys(item, &format!("{prefix}[]"), paths);
            }
        }
        _ => {}
    }
}

/// One SDP section: `session`, or an m-line's media and protocol, with the
/// names of its attributes and other lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Section {
    pub(crate) media: String,
    pub(crate) port_zero: bool,
    pub(crate) attributes: BTreeSet<String>,
}

pub(crate) fn sdp_shape(sdp: &str) -> Vec<Section> {
    let mut sections = vec![Section {
        media: "session".into(),
        port_zero: false,
        attributes: BTreeSet::new(),
    }];
    for line in sdp.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Some((kind, value)) = line.split_once('=') else {
            continue;
        };
        if kind == "m" {
            let parts: Vec<&str> = value.split_whitespace().collect();
            sections.push(Section {
                media: format!(
                    "{} {}",
                    parts.first().unwrap_or(&""),
                    parts.get(2).unwrap_or(&"")
                ),
                port_zero: parts.get(1) == Some(&"0"),
                attributes: BTreeSet::new(),
            });
            continue;
        }
        let name = if kind == "a" {
            format!("a={}", value.split(':').next().unwrap_or(""))
        } else {
            format!("{kind}=")
        };
        if let Some(section) = sections.last_mut() {
            section.attributes.insert(name);
        }
    }
    sections
}

/// Key paths of every SDP blob in `value`.
pub(crate) fn sdps(value: &Value) -> Vec<(String, String)> {
    let mut found = Vec::new();
    walk_sdps(value, "", &mut found);
    found
}

fn walk_sdps(value: &Value, prefix: &str, found: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    masked_key(key)
                } else {
                    format!("{prefix}.{}", masked_key(key))
                };
                walk_sdps(child, &path, found);
            }
        }
        Value::String(text) if text.starts_with("v=0") => {
            found.push((prefix.to_string(), text.clone()));
        }
        _ => {}
    }
}

fn compared_headers(headers: &BTreeSet<String>) -> BTreeSet<String> {
    headers
        .iter()
        .filter(|h| {
            *h == "content-type" || COMPARED_HEADER_PREFIXES.iter().any(|p| h.starts_with(p))
        })
        .cloned()
        .collect()
}

fn media_type(content_type: Option<&str>) -> String {
    content_type
        .and_then(|c| c.split(';').next())
        .map(|c| c.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "-".into())
}

/// Where Snak's `ours` differs in shape from the web client's `real` step.
pub(crate) fn differences(label: &str, real: &Step, ours: &Request) -> Vec<String> {
    let mut found = Vec::new();
    if real.method != ours.method {
        found.push(format!(
            "{label}: method {} where Snak sends {}",
            real.method, ours.method
        ));
    }
    let (theirs, mine) = (
        media_type(real.content_type.as_deref()),
        media_type(ours.content_type.as_deref()),
    );
    if theirs != mine {
        found.push(format!(
            "{label}: content type {theirs} where Snak sends {mine}"
        ));
    }
    let (theirs, mine) = (
        compared_headers(&real.headers),
        compared_headers(&ours.headers),
    );
    found.extend(
        theirs
            .difference(&mine)
            .map(|h| format!("{label}: missing header {h}")),
    );
    found.extend(
        mine.difference(&theirs)
            .map(|h| format!("{label}: extra header {h}")),
    );
    let (theirs, mine) = (key_paths(&real.request), key_paths(&ours.body));
    found.extend(
        theirs
            .difference(&mine)
            .map(|k| format!("{label}: missing key {k}")),
    );
    found.extend(
        mine.difference(&theirs)
            .map(|k| format!("{label}: extra key {k}")),
    );
    let mine: Vec<(String, String)> = sdps(&ours.body);
    for (path, sdp) in sdps(&real.request) {
        match mine.iter().find(|(p, _)| *p == path) {
            Some((_, ours)) => {
                found.extend(sdp_differences(&format!("{label} sdp"), &sdp, ours));
            }
            None => found.push(format!("{label}: Snak sends no SDP at {path}")),
        }
    }
    found
}

/// Where `ours` differs in structure from `real`: m-lines, then attribute
/// names per section.
pub(crate) fn sdp_differences(label: &str, real: &str, ours: &str) -> Vec<String> {
    let (theirs, mine) = (sdp_shape(real), sdp_shape(ours));
    let mut found = Vec::new();
    for index in 0..theirs.len().max(mine.len()) {
        let (t, m) = (theirs.get(index), mine.get(index));
        let name = |s: Option<&Section>| s.map_or("-".to_string(), |s| s.media.clone());
        if t.map(|s| &s.media) != m.map(|s| &s.media) {
            found.push(format!(
                "{label}: section {index} is {} where Snak has {}",
                name(t),
                name(m)
            ));
            continue;
        }
        let (Some(t), Some(m)) = (t, m) else {
            continue;
        };
        if t.port_zero != m.port_zero {
            let state = |zero: bool| if zero { "refused" } else { "live" };
            found.push(format!(
                "{label}: section {index} ({}) is {} where Snak's is {}",
                t.media,
                state(t.port_zero),
                state(m.port_zero)
            ));
        }
        found.extend(
            t.attributes
                .difference(&m.attributes)
                .map(|a| format!("{label}: section {index} ({}) missing {a}", t.media)),
        );
        found.extend(
            m.attributes
                .difference(&t.attributes)
                .map(|a| format!("{label}: section {index} ({}) extra {a}", t.media)),
        );
    }
    found
}
