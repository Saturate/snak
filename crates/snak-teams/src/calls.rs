// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Request shapes ported from ost (https://github.com/eisbaw/ost,
// src/calling/signaling.rs, call_test.rs and turn.rs at 0892144), MIT
// licensed; ost's notice is in crates/snak-calls/LICENSE-ost.

//! Teams call signalling: placing a call through the conversation service
//! (`epconv`), answering, acknowledging, hanging up, and fetching TURN
//! credentials. Media lives in `snak-calls`; this module only speaks to
//! Teams. Answering and placing are each checked against one recorded web
//! client call (`call_control/e2e/replay.rs` and `replay_placed.rs`), never
//! against a live one (#64).

use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use serde_json::{Value, json};
use snak_calls::turn::{RelayConfig, TurnServer, TurnTransport, parse_turn_url};

use crate::auth::scope;
use crate::client::{TeamsClient, decode};
use crate::error::{CoreError, Result};
use crate::trouter::{PushSession, random_uuid, trusted_url};

/// Content type of every SDP blob Snak sends. ost sends `application/sdp`
/// from the desktop registration Snak also uses; today's web client sends
/// `application/sdp-ngc-1.0`. Which one Teams wants from Snak is open (#64).
pub const SDP_CONTENT_TYPE: &str = "application/sdp";

/// Teams' "Echo / Sound Test Service" bot.
pub const ECHO_BOT_MRI: &str = "28:cf28171e-fcfd-47e4-a1d6-79460b0b3ca0";

const SKYPE_CLIENT: &str = "SkypeSpaces/1415/teams-cli/TsCallingVersion=2025.49.01.15";
const TEAMS_RING: &str = "general";
const TEAMS_REFERER: &str = "https://teams.microsoft.com/";
const LANGUAGE: &str = "en-US";
const ENDPOINT_CAPABILITIES: u64 = 73_463;
const CLIENT_ENDPOINT_CAPABILITIES: u64 = 9_336_554;
const HOLOGRAPHIC_CAPABILITIES: u64 = 3;
const PARTICIPANT_ID_MAX: usize = 64;
const REPORT_MODE: &str = "FullInformation";
/// What makes a placed call the sound test, in its `conversationRequest`.
const TEST_CALL_SCENARIO: &str = "UserInitiatedTestCall";
/// The id of the first `mediaDescriptions` a call sends: the web client's
/// offer describes its extra video m-lines there, and Snak's offer has
/// none to describe.
const FIRST_MEDIA_DESCRIPTIONS_REQUEST: u64 = 1;
/// The sequence number of the first endpoint state a call reports.
const FIRST_ENDPOINT_STATE: u64 = 1;
/// The web client's `x-ms-migration` on every call request.
const MIGRATION: &str = "True";
/// `mids` of the web client's channel parameters: every m-line.
const ALL_MIDS: &str = "*";
/// The bandwidth the media path starts from, before it measures any.
const SEND_SIDE_BANDWIDTH_SEED_BPS: u64 = 500_000;
/// Where the call is made from when the system locale names no country,
/// matching the `en-US` Snak speaks as.
const DEFAULT_CLIENT_LOCATION: &str = "US";
const LOCALE_VARIABLES: [&str; 3] = ["LC_ALL", "LC_MESSAGES", "LANG"];

const RELAY_TOKEN_URL: &str = "https://api.flightproxy.teams.microsoft.com/api/v2/ep/relay/token";
const DEFAULT_TURN_HOST: &str = "api.flightproxy.teams.microsoft.com";
const DEFAULT_TURN_PORT: u16 = 3478;
const DEFAULT_RELAY_TTL_SECS: u32 = 3600;

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// The keep-alive interval when Teams names none: the only value seen
/// (`callKeepAliveInterval` in the 2026-12-04 capture), in seconds.
const DEFAULT_KEEP_ALIVE_SECS: u64 = 2_700;
/// The web client sends its keep-alive at this share of the interval.
const KEEP_ALIVE_SHARE: f64 = 0.9;
const RINGING: &str = "ringing";
const DECLINE_CODE: u64 = 603;
/// `callTransactionEnd` code of a call cancelled before it was answered, as
/// the web client's `cancelOutgoingCall` sends it; the phrase is the same
/// for any call the user ends.
const CANCEL_CODE: u64 = 487;
const LOCAL_USER_INITIATED: &str = "CallEndReasonLocalUserInitiated";
const CONVERSATION_END_PHRASE: &str = "ConversationEndNoModalityConnected";
const CALLBACK_HASH_SEED: u32 = 0x811c_9dc5;
const CALLBACK_HASH_PRIME: u32 = 0x0100_0193;

const CONVERSATION_LINKS: [&str; 9] = [
    "conversationEnd",
    "conversationUpdate",
    "localParticipantUpdate",
    "addParticipantSuccess",
    "addParticipantFailure",
    "addModalitySuccess",
    "addModalityFailure",
    "confirmUnmute",
    "receiveMessage",
];

const ATTACH_CONVERSATION_LINKS: [&str; 6] = [
    "conversationEnd",
    "conversationUpdate",
    "localParticipantUpdate",
    "addParticipantSuccess",
    "addParticipantFailure",
    "receiveMessage",
];

const ACCEPTANCE_LINKS: [&str; 6] = [
    "mediaRenegotiation",
    "transfer",
    "replacement",
    "balanceUpdate",
    "retargetCompletion",
    "controlVideoStreaming",
];

/// The signed-in user as a call participant.
#[derive(Debug, Clone)]
pub struct Caller {
    /// e.g. `8:orgid:<object id>`.
    pub mri: String,
    pub display_name: String,
    /// Fresh per call.
    pub participant_id: String,
    /// Ties every request about one call together, as
    /// `x-microsoft-skype-chain-id` and an answer's `debugContent.callId`.
    /// The web client uses the ring's call id; fresh for a placed call.
    pub chain_id: String,
    /// Names our media leg in every SDP sent for the call; fresh per call,
    /// as 32 upper-case hex digits like the web client's.
    pub media_leg_id: String,
}

impl Caller {
    pub fn new(mri: String, display_name: String) -> Self {
        Self {
            mri,
            display_name,
            participant_id: random_uuid(),
            chain_id: random_uuid(),
            media_leg_id: random_uuid().replace('-', "").to_ascii_uppercase(),
        }
    }

    fn as_participant(&self, endpoint_id: &str) -> Value {
        json!({
            "id": self.mri,
            "displayName": self.display_name,
            "endpointId": endpoint_id,
            "participantId": self.participant_id,
            "languageId": LANGUAGE,
        })
    }
}

/// Where Teams sends a call's events: paths under the Trouter session, which
/// come back over the push socket as [`CallSignal`]s.
#[derive(Clone)]
pub struct Callbacks {
    base: String,
    endpoint_id: String,
}

impl std::fmt::Debug for Callbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Callbacks").finish_non_exhaustive()
    }
}

impl Callbacks {
    pub fn new(session: &PushSession) -> Self {
        Self::from_parts(session.surl(), session.endpoint_id())
    }

    fn from_parts(surl: &str, endpoint_id: &str) -> Self {
        Self {
            base: format!("{}/callAgent/{endpoint_id}", surl.trim_end_matches('/')),
            endpoint_id: endpoint_id.to_string(),
        }
    }

    /// `{surl}/callAgent/{endpoint}/{hash}/{path}`; the per-path hash
    /// matches the web client's pattern.
    pub fn link(&self, path: &str) -> String {
        let hash = self
            .endpoint_id
            .bytes()
            .chain(path.bytes())
            .fold(CALLBACK_HASH_SEED, |h, b| {
                (h ^ u32::from(b)).wrapping_mul(CALLBACK_HASH_PRIME)
            });
        format!("{}/{hash:08x}/{path}", self.base)
    }

    fn conversation_links(&self) -> Value {
        named_links(self, "conversation", &CONVERSATION_LINKS)
    }
}

fn named_links(callbacks: &Callbacks, prefix: &str, names: &[&str]) -> Value {
    Value::Object(
        names
            .iter()
            .map(|name| {
                (
                    (*name).to_string(),
                    Value::String(callbacks.link(&format!("{prefix}/{name}/"))),
                )
            })
            .collect(),
    )
}

/// Who a placed call goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callee {
    /// The sound test bot, which plays back what it hears.
    EchoBot,
    /// A person, in the one-on-one chat `thread_id`.
    Person {
        mri: String,
        thread_id: String,
        video: bool,
    },
}

impl Callee {
    fn thread_id(&self) -> String {
        match self {
            Self::EchoBot => preview_thread_id(),
            Self::Person { thread_id, .. } => thread_id.clone(),
        }
    }

    fn mri(&self) -> &str {
        match self {
            Self::EchoBot => ECHO_BOT_MRI,
            Self::Person { mri, .. } => mri,
        }
    }

    /// The callee is added once Teams accepted our own leg, as the web
    /// client adds the sound test bot; a person is invited in the epconv
    /// itself.
    pub fn added_once_accepted(&self) -> bool {
        matches!(self, Self::EchoBot)
    }
}

/// The chat the web client names when it adds the sound test bot: a
/// fresh `19:preview-<uuid>` per call, a thread nobody created first.
fn preview_thread_id() -> String {
    format!("19:preview-{}", random_uuid())
}

fn modalities(video: bool) -> Vec<&'static str> {
    if video {
        vec!["Audio", "Video"]
    } else {
        vec!["Audio"]
    }
}

/// Body of the single `epconv` POST that creates the conversation and
/// joins it with our SDP offer, in the web client's shape. A sound test
/// names no chat and nobody to call, as the web client's doesn't: the bot
/// is added once Teams accepts. A person, whom no capture shows the web
/// client calling, is invited here by name in their chat, as rusty-teams
/// invites people to a call Teams' conference service runs.
pub fn place_call_body(
    caller: &Caller,
    callbacks: &Callbacks,
    callee: &Callee,
    callee_name: &str,
    sdp_offer: &str,
) -> Value {
    let echo = matches!(callee, Callee::EchoBot);
    let (to, group_chat, call_modalities) = match callee {
        Callee::EchoBot => (
            json!([]),
            Value::Null,
            json!(["Audio", "Video", "ScreenViewer"]),
        ),
        Callee::Person { mri, video, .. } => (
            json!([{ "id": mri, "displayName": callee_name }]),
            json!({ "threadId": callee.thread_id(), "messageId": null }),
            json!(modalities(*video)),
        ),
    };
    let mut body = json!({
        "conversationRequest": {
            "conversationType": null,
            "subject": null,
            "suppressDialout": echo,
            "roster": {
                "type": "Delta",
                "rosterUpdate": callbacks.link("conversation/rosterUpdate/"),
            },
            "properties": {
                "allowConversationWithoutHost": true,
                "enableGroupCallEventMessages": true,
                "enableGroupCallUpgradeMessage": false,
                "enableGroupCallMeetupGeneration": false,
            },
            "links": callbacks.conversation_links(),
        },
        "contentSharing": null,
        "participants": {
            "from": caller.as_participant(&callbacks.endpoint_id),
            "to": to,
        },
        "capabilities": null,
        "endpointCapabilities": ENDPOINT_CAPABILITIES,
        "clientEndpointCapabilities": CLIENT_ENDPOINT_CAPABILITIES,
        "endpointMetadata": { "holographicCapabilities": HOLOGRAPHIC_CAPABILITIES },
        "groupContext": null,
        "groupChat": group_chat,
        "meetingInfo": null,
        "meetingData": null,
        "endpointState": {
            "endpointStateSequenceNumber": FIRST_ENDPOINT_STATE,
            "endpointProperties": {
                "additionalEndpointProperties": { "infoShownInReportMode": REPORT_MODE },
            },
        },
        "callInvitation": {
            "callModalities": call_modalities,
            "replaces": null,
            "transferor": null,
            "clientTransferContext": null,
            "customContext": null,
            "links": {
                "progress": callbacks.link("call/progress/"),
                "mediaAnswer": callbacks.link("call/mediaAnswer/"),
                "acceptance": callbacks.link("call/acceptance/"),
                "redirection": callbacks.link("call/redirection/"),
                "end": callbacks.link("call/end/"),
            },
            "clientContentForMediaController": media_controller_links(callbacks),
            "pstnContent": {
                "emergencyCallCountry": "",
                "platformName": "teams-cli",
                "publicApiCall": false,
            },
            "emergencyContent": null,
            "mediaContent": media_content(caller, sdp_offer),
            "voicemailSettings": {},
            "locationContent": null,
            "networkContent": null,
            "areaContent": null,
        },
        "debugContent": { "ecsEtag": "\"0\"" },
    });
    if echo && let Some(request) = body["conversationRequest"].as_object_mut() {
        request.insert("scenario".into(), Value::String(TEST_CALL_SCENARIO.into()));
    }
    if let Some(media) = body["callInvitation"]["mediaContent"].as_object_mut() {
        media.insert(
            "mediaDescriptions".into(),
            json!({ "descriptions": [], "requestId": FIRST_MEDIA_DESCRIPTIONS_REQUEST }),
        );
    }
    body
}

/// Body of the `/add` POST that brings the sound test bot into the
/// conversation, in the web client's shape.
pub fn invite_body(caller: &Caller, callbacks: &Callbacks, callee: &Callee) -> Value {
    json!({
        "disableUnmute": false,
        "participants": {
            "from": caller.as_participant(&callbacks.endpoint_id),
            "to": [{ "id": callee.mri(), "participantId": random_uuid() }],
        },
        "participantInvitationData": {},
        "replacementDetails": null,
        "groupContext": null,
        "groupChat": { "threadId": callee.thread_id(), "messageId": null },
        "links": {
            "addParticipantSuccess": callbacks.link("conversation/addParticipantSuccess/"),
            "addParticipantFailure": callbacks.link("conversation/addParticipantFailure/"),
        },
    })
}

/// The links Teams sends a call's later events to once it is accepted,
/// on either side: the same names in our acceptances and in our answers
/// to Teams' acceptances.
fn acceptance_links(callbacks: &Callbacks) -> Value {
    let mut links = named_links(callbacks, "call", &ACCEPTANCE_LINKS);
    if let Some(map) = links.as_object_mut() {
        map.insert(
            "updateMediaDescriptions".into(),
            Value::String(callbacks.link("call/updateMediaDescriptions")),
        );
    }
    links
}

/// What the web client answers Teams' acceptance of a call it placed with,
/// as the body of its reply to that push: the call's callbacks. It sends
/// no request to the acceptance's `acknowledgement` link.
pub fn acceptance_acknowledgement_body(callbacks: &Callbacks) -> Value {
    json!({ "callAcceptanceAcknowledgement": { "links": acceptance_links(callbacks) } })
}

pub fn media_answer_body(sdp_answer: &str) -> Value {
    json!({ "mediaContent": { "blob": sdp_answer, "contentType": SDP_CONTENT_TYPE } })
}

pub fn acceptance_body(video: bool, microphone_on: bool) -> Value {
    json!({
        "acceptedCallModalities": modalities(video),
        "endpointMetadata": { "isCallMediaCaptured": false, "isMicrophoneOn": microphone_on },
    })
}

/// The `mediaContent` of the web client's acceptances and answers: the SDP,
/// where the call is made from, the media path's starting parameters, and
/// our media leg.
fn media_content(caller: &Caller, sdp: &str) -> Value {
    json!({
        "blob": sdp,
        "contentType": SDP_CONTENT_TYPE,
        "clientLocation": client_location(),
        "applyChannelParameters": {
            "multiChannelParameter": { "mids": [ALL_MIDS], "mediaParameter": media_parameter() },
        },
        "mediaLegId": caller.media_leg_id,
    })
}

/// The channel parameters the web client sends, a JSON document in a
/// string: the send-side bandwidth estimate to start from.
fn media_parameter() -> String {
    json!({ "sendSideBWSeed": { "seedValueBitsPerSec": SEND_SIDE_BANDWIDTH_SEED_BPS } }).to_string()
}

/// The country the call is made from, which the web client takes from the
/// browser's locale. Never waits: until [`look_up_system_locale`] has
/// finished, the system's locale counts as unknown.
fn client_location() -> String {
    location_from(
        LOCALE_VARIABLES.iter().map(|name| std::env::var(name).ok()),
        || SYSTEM_LOCALE.get().cloned().flatten(),
    )
}

/// The user's system locale, once [`look_up_system_locale`] has read it.
static SYSTEM_LOCALE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
/// How long reading the system locale may take before it counts as unknown.
const SYSTEM_LOCALE_TIMEOUT: Duration = Duration::from_secs(2);
const SYSTEM_LOCALE_POLL: Duration = Duration::from_millis(20);

/// Reads the system locale once, on a thread of its own, so no request
/// ever waits on it.
fn look_up_system_locale() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| SYSTEM_LOCALE.get_or_init(system_locale));
    });
}

/// The first locale variable that is set decides, as in POSIX: its
/// country, or [`DEFAULT_CLIENT_LOCATION`] when it names none (`C`). With
/// none set, the system's locale (`system`) does the same.
fn location_from(
    variables: impl Iterator<Item = Option<String>>,
    system: impl FnOnce() -> Option<String>,
) -> String {
    let locale = variables
        .flatten()
        .find(|value| !value.is_empty())
        .or_else(system);
    locale
        .as_deref()
        .and_then(locale_country)
        .unwrap_or_else(|| DEFAULT_CLIENT_LOCATION.to_string())
}

/// The macOS user locale, e.g. `en_NZ`, which GUI apps get no variable
/// for, read with `defaults` within [`SYSTEM_LOCALE_TIMEOUT`]. Never in
/// tests, which must not read the user's settings.
fn system_locale() -> Option<String> {
    if cfg!(test) || !cfg!(target_os = "macos") {
        return None;
    }
    let mut child = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLocale"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < SYSTEM_LOCALE_TIMEOUT => {
                std::thread::sleep(SYSTEM_LOCALE_POLL);
            }
            _ => {
                child.kill().ok();
                child.wait().ok();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `fr_FR.UTF-8` or `en-GB` gives the upper-case country, if it has one.
fn locale_country(locale: &str) -> Option<String> {
    let tag = locale.split(['.', '@']).next()?;
    let country = tag.split(['_', '-']).nth(1)?;
    (country.len() == 2 && country.bytes().all(|b| b.is_ascii_alphabetic()))
        .then(|| country.to_ascii_uppercase())
}

/// `…/conv/<id>?q` becomes `…/conv/<id>/add?q`.
fn add_url(controller: &Url) -> Url {
    let mut url = controller.clone();
    let path = format!("{}/add", controller.path().trim_end_matches('/'));
    url.set_path(&path);
    url
}

/// `…/leg?q` becomes `…/leg/end?q`, for hanging up without an `end` link.
fn leg_end_url(call_leg: &Url) -> Url {
    let mut url = call_leg.clone();
    let path = format!("{}/end", call_leg.path().trim_end_matches('/'));
    url.set_path(&path);
    url
}

/// The conversation service URL from the authz response's `regionGtms`.
pub fn epconv_url(region_gtms: &Value) -> Option<String> {
    if let Some(url) = region_gtms
        .get("calling_conversationServiceUrl")
        .and_then(Value::as_str)
    {
        return Some(url.to_string());
    }
    let potential = region_gtms
        .get("calling_potentialCallRequestUrl")
        .and_then(Value::as_str)?;
    Some(match potential.find("/api/v2/") {
        Some(index) => format!("{}/api/v2/epconv", &potential[..index]),
        None => potential.replace("/cc/v1/potentialcall", "/epconv"),
    })
}

/// A link Teams sent; only Microsoft hosts over https are followed, since
/// each request carries a token.
fn trusted(raw: &str) -> Result<Url> {
    trusted_url(raw).map_err(|_| CoreError::UntrustedLink)
}

fn link(value: &Value, pointer: &str) -> Option<Url> {
    trusted(value.pointer(pointer)?.as_str()?).ok()
}

/// Where a placed call can be driven from.
#[derive(Clone)]
pub struct PlacedCall {
    pub conversation_controller: Url,
    /// Where the callee is added, from the epconv answer's `links`.
    pub add_participant: Option<Url>,
    /// Where to tell the conversation what our endpoint can do.
    pub update_endpoint_metadata: Option<Url>,
    /// Where to leave the conversation, from the epconv answer's `links`.
    pub leave: Option<Url>,
}

/// How to leave a call's conversation: the web client ends calls this
/// way, a placed call still ringing as cancelled (487), any other as a
/// plain hang-up (0).
#[derive(Clone)]
pub struct Leave {
    pub url: Url,
    from: Value,
    chain_id: String,
}

impl std::fmt::Debug for Leave {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Leave").finish_non_exhaustive()
    }
}

impl Leave {
    pub fn new(url: Url, caller: &Caller, callbacks: &Callbacks) -> Self {
        Self {
            url,
            from: caller.as_participant(&callbacks.endpoint_id),
            chain_id: caller.chain_id.clone(),
        }
    }

    /// The body: `cancelled` for a placed call the callee never answered.
    pub fn body(&self, cancelled: bool) -> Value {
        let code = if cancelled { CANCEL_CODE } else { 0 };
        json!({
            "participants": { "from": self.from },
            "conversationTransactionEnd": {
                "reason": "noError",
                "code": 0,
                "phrase": CONVERSATION_END_PHRASE,
            },
            "callTransactionEnd": {
                "code": code,
                "subCode": 0,
                "phrase": LOCAL_USER_INITIATED,
                "resultCategories": ["Success"],
            },
        })
    }
}

impl std::fmt::Debug for PlacedCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlacedCall").finish_non_exhaustive()
    }
}

fn parse_placed_call(body: &Value, location: Option<&str>) -> Result<PlacedCall> {
    let controller = body
        .pointer("/conversationController")
        .or_else(|| body.pointer("/conversationResponse/conversationController"))
        .and_then(Value::as_str)
        .or(location)
        .ok_or(CoreError::MissingField {
            url: "epconv".into(),
            field: "conversationController",
        })?;
    Ok(PlacedCall {
        conversation_controller: trusted(controller)?,
        add_participant: link(body, "/links/addParticipantAndModality"),
        update_endpoint_metadata: link(body, "/links/updateEndpointMetadata"),
        leave: link(body, "/links/leave")
            .or_else(|| link(body, "/conversationResponse/links/leave")),
    })
}

/// Why the far end or the service ended a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallEnd {
    pub code: u64,
    pub sub_code: u64,
    pub phrase: String,
}

impl CallEnd {
    fn from(value: &Value) -> Self {
        Self {
            code: value.get("code").and_then(Value::as_u64).unwrap_or(0),
            sub_code: value.get("subCode").and_then(Value::as_u64).unwrap_or(0),
            phrase: value
                .get("phrase")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }
}

/// The far end accepted the call.
#[derive(Clone)]
pub struct Acceptance {
    pub sdp_answer: Option<String>,
    pub call_leg: Option<Url>,
    pub end: Option<Url>,
    /// How often the leg wants a keep-alive, from `callKeepAliveInterval`.
    pub keep_alive: Option<Duration>,
}

impl std::fmt::Debug for Acceptance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Acceptance")
            .field("has_sdp", &self.sdp_answer.is_some())
            .finish_non_exhaustive()
    }
}

impl Acceptance {
    /// Where to hang up: the `end` link, or the call leg's `/end`.
    pub fn end_url(&self) -> Option<Url> {
        self.end
            .clone()
            .or_else(|| self.call_leg.as_ref().map(leg_end_url))
    }

    pub fn keep_alive(&self) -> Option<KeepAlive> {
        KeepAlive::for_leg(self.call_leg.as_ref(), self.keep_alive)
    }
}

/// Where and how often to tell Teams an active call is still up. The web
/// client POSTs [`keep_alive_body`] to the call leg every 90% of the leg's
/// `callKeepAliveInterval`, and stops when the leg answers 404.
#[derive(Clone)]
pub struct KeepAlive {
    pub call_leg: Url,
    pub every: Duration,
}

impl std::fmt::Debug for KeepAlive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeepAlive")
            .field("every", &self.every)
            .finish_non_exhaustive()
    }
}

impl KeepAlive {
    /// `None` without a call leg to send to.
    pub fn for_leg(call_leg: Option<&Url>, interval: Option<Duration>) -> Option<Self> {
        let interval = interval
            .filter(|i| !i.is_zero())
            .unwrap_or(Duration::from_secs(DEFAULT_KEEP_ALIVE_SECS));
        Some(Self {
            call_leg: call_leg?.clone(),
            every: interval.mul_f64(KEEP_ALIVE_SHARE),
        })
    }
}

fn keep_alive_interval(value: &Value) -> Option<Duration> {
    value
        .get("callKeepAliveInterval")
        .and_then(Value::as_u64)
        .map(Duration::from_secs)
}

/// Body of the periodic keep-alive POST to an active call leg.
pub fn keep_alive_body() -> Value {
    json!({ "callParticipantUpdate": {} })
}

/// Body of the POST that tells the caller this endpoint is ringing.
pub fn progress_body(caller: &Caller, callbacks: &Callbacks) -> Value {
    json!({
        "callProgress": {
            "sender": caller.as_participant(&callbacks.endpoint_id),
            "status": RINGING,
            "phrase": RINGING,
        },
    })
}

/// Links in an incoming call notification. The web client's pushes carry
/// `attach`, `progress` and `reject` with no offer: the callee attaches,
/// accepts with its own offer, and the caller's media arrives as a
/// [`CallSignal::Negotiation`]. ost's carry `acceptance`, `end`,
/// `mediaAnswer` and the offer inline.
#[derive(Clone, Default)]
pub struct IncomingLinks {
    pub attach: Option<Url>,
    pub acceptance: Option<Url>,
    pub media_answer: Option<Url>,
    pub progress: Option<Url>,
    pub reject: Option<Url>,
    pub end: Option<Url>,
}

impl std::fmt::Debug for IncomingLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncomingLinks")
            .field("attach", &self.attach.is_some())
            .field("acceptance", &self.acceptance.is_some())
            .field("media_answer", &self.media_answer.is_some())
            .field("progress", &self.progress.is_some())
            .field("reject", &self.reject.is_some())
            .field("end", &self.end.is_some())
            .finish()
    }
}

/// An incoming call, as far as answering it goes.
#[derive(Clone)]
pub struct IncomingOffer {
    pub call_id: String,
    pub links: IncomingLinks,
    pub sdp_offer: Option<String>,
    pub video: bool,
    /// More than two people, from `conversationInvitation.isMultiParty`.
    pub group: bool,
    /// The conversation the call belongs to, joined while attaching.
    pub conversation_controller: Option<Url>,
    /// The caller's display name, from the invite's `from`.
    pub caller_name: Option<String>,
    /// The participant id Teams gave this user's leg of the call, from the
    /// invite's `to`. The web client speaks as it in every request.
    pub participant_id: Option<String>,
}

impl std::fmt::Debug for IncomingOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncomingOffer")
            .field("links", &self.links)
            .field("has_sdp", &self.sdp_offer.is_some())
            .field("video", &self.video)
            .field("group", &self.group)
            .field("has_caller_name", &self.caller_name.is_some())
            .field("has_conversation", &self.conversation_controller.is_some())
            .field("has_participant_id", &self.participant_id.is_some())
            .finish_non_exhaustive()
    }
}

/// Reads the decoded `cp` payload of an incoming call push, in either the
/// web client's shape (`callNotification`) or ost's (`callInvitation`).
pub fn parse_incoming_offer(call_id: &str, payload: &Value) -> Option<IncomingOffer> {
    let invitation = payload
        .get("callNotification")
        .or_else(|| payload.get("callInvitation"))?;
    let links = |name: &str| link(invitation, &format!("/links/{name}"));
    let video = offers_video(invitation);
    Some(IncomingOffer {
        call_id: call_id.to_string(),
        links: IncomingLinks {
            attach: links("attach"),
            acceptance: links("acceptance"),
            media_answer: links("mediaAnswer"),
            progress: links("progress"),
            reject: links("reject"),
            end: links("end"),
        },
        sdp_offer: invitation
            .pointer("/mediaContent/blob")
            .and_then(Value::as_str)
            .map(str::to_string),
        video,
        group: payload
            .pointer("/conversationInvitation/isMultiParty")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        conversation_controller: link(payload, "/conversationInvitation/conversationController"),
        caller_name: invitation
            .pointer("/from/displayName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        participant_id: invitation
            .pointer("/to/participantId")
            .or_else(|| payload.pointer("/debugContent/participantId"))
            .and_then(Value::as_str)
            .filter(|id| is_participant_id(id))
            .map(str::to_string),
    })
}

fn is_participant_id(id: &str) -> bool {
    (1..=PARTICIPANT_ID_MAX).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn offers_video(invitation: &Value) -> bool {
    invitation
        .get("callModalities")
        .and_then(Value::as_array)
        .is_some_and(|m| {
            m.iter()
                .any(|m| m.as_str().is_some_and(|m| m.eq_ignore_ascii_case("video")))
        })
}

/// Body of the `attach` POST that turns a ringing notification into a call
/// leg we can accept, in the web client's shape: our `end` callback, and a
/// `join` of the call's conversation when the notification named one.
pub fn attach_body(
    caller: &Caller,
    callbacks: &Callbacks,
    conversation_controller: Option<&Url>,
) -> Value {
    let join = conversation_controller.map(|url| {
        json!({
            "input": {
                "capabilities": null,
                "endpointCapabilities": ENDPOINT_CAPABILITIES,
                "conversationRequest": {
                    "roster": {
                        "type": "Delta",
                        "rosterUpdate": callbacks.link("conversation/rosterUpdate/"),
                    },
                    "links": named_links(callbacks, "conversation", &ATTACH_CONVERSATION_LINKS),
                },
                "endpointMetadata": {},
                "participants": { "from": caller.as_participant(&callbacks.endpoint_id) },
            },
            "name": "join",
            "url": url.as_str(),
            "waitForResponse": true,
        })
    });
    json!({
        "attach": {
            "requireMediaContent": false,
            "links": { "end": callbacks.link("call/end/") },
            "locationContent": null,
            "networkContent": null,
            "areaContent": null,
        },
        "capabilities": null,
        "endpointCapabilities": ENDPOINT_CAPABILITIES,
        "additionalActions": join.into_iter().collect::<Vec<_>>(),
        "debugContent": { "ecsEtag": "\"0\"" },
    })
}

/// The call leg `attach` hands back: where to accept, answer and refuse.
#[derive(Clone, Default)]
pub struct AttachedCall {
    pub acceptance: Option<Url>,
    pub media_answer: Option<Url>,
    pub progress: Option<Url>,
    /// The web client's `callLeg` link here ends in `/reject`.
    pub reject: Option<Url>,
    /// Never seen from the web client, which gets the caller's media only
    /// after accepting; read in case the service sends it here.
    pub sdp_offer: Option<String>,
    pub video: bool,
    /// The joined conversation's `leave` link, from the `join` answer.
    pub leave: Option<Url>,
    /// Where the joined conversation takes our mute state, from the `join`
    /// answer.
    pub update_endpoint_state: Option<Url>,
    /// Where the joined conversation takes our endpoint's metadata, from
    /// the `join` answer.
    pub update_endpoint_metadata: Option<Url>,
}

impl std::fmt::Debug for AttachedCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachedCall")
            .field("acceptance", &self.acceptance.is_some())
            .field("media_answer", &self.media_answer.is_some())
            .field("progress", &self.progress.is_some())
            .field("reject", &self.reject.is_some())
            .field("has_sdp", &self.sdp_offer.is_some())
            .field("leave", &self.leave.is_some())
            .field(
                "update_endpoint_state",
                &self.update_endpoint_state.is_some(),
            )
            .field(
                "update_endpoint_metadata",
                &self.update_endpoint_metadata.is_some(),
            )
            .finish_non_exhaustive()
    }
}

pub fn parse_attached_call(body: &Value) -> Option<AttachedCall> {
    let invitation = body.get("callInvitation")?;
    let links = |name: &str| link(invitation, &format!("/links/{name}"));
    let joined = |name: &str| {
        body.get("additionalActionResponses")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|action| link(action, &format!("/output/links/{name}")))
    };
    Some(AttachedCall {
        acceptance: links("acceptance"),
        media_answer: links("mediaAnswer"),
        progress: links("progress"),
        reject: links("callLeg").or_else(|| links("reject")),
        sdp_offer: invitation
            .pointer("/mediaContent/blob")
            .and_then(Value::as_str)
            .map(str::to_string),
        video: offers_video(invitation),
        leave: joined("leave"),
        update_endpoint_state: joined("updateEndpointState"),
        update_endpoint_metadata: joined("updateEndpointMetadata"),
    })
}

/// Body of the POST that tells the joined conversation whether we are
/// muted, in the web client's shape; it sends this once, just before
/// accepting.
pub fn endpoint_state_body(caller: &Caller, callbacks: &Callbacks, muted: bool) -> Value {
    json!({
        "from": caller.as_participant(&callbacks.endpoint_id),
        "endpointState": {
            "state": { "isMuted": muted },
            "endpointProperties": {
                "additionalEndpointProperties": { "infoShownInReportMode": REPORT_MODE },
            },
            "endpointStateSequenceNumber": FIRST_ENDPOINT_STATE,
        },
    })
}

/// Body of the PUT that tells the joined conversation what our endpoint
/// can do, in the web client's shape; it sends this once, just after
/// accepting.
pub fn endpoint_metadata_body(caller: &Caller, callbacks: &Callbacks) -> Value {
    json!({
        "participants": { "from": caller.as_participant(&callbacks.endpoint_id) },
        "endpointMetadata": { "holographicCapabilities": HOLOGRAPHIC_CAPABILITIES },
    })
}

/// Body of the web client's `accept` POST: our SDP offer, and the callbacks
/// the caller's media and later events come back on.
pub fn call_acceptance_body(
    caller: &Caller,
    callbacks: &Callbacks,
    sdp_offer: &str,
    video: bool,
) -> Value {
    let links = acceptance_links(callbacks);
    json!({
        "callAcceptance": {
            "acceptedBy": caller.as_participant(&callbacks.endpoint_id),
            "acceptedCallModalities": modalities(video),
            "capabilities": null,
            "endpointCapabilities": ENDPOINT_CAPABILITIES,
            "clientEndpointCapabilities": CLIENT_ENDPOINT_CAPABILITIES,
            "links": links,
            "clientContentForMediaController": media_controller_links(callbacks),
            "mediaContent": media_content(caller, sdp_offer),
            "pstnContent": {
                "emergencyCallCountry": "",
                "platformName": "teams-cli",
                "publicApiCall": false,
            },
            "callKeepAliveInterval": null,
        },
    })
}

/// The accepted leg, from the `accept` response's
/// `callAcceptanceAcknowledgement`.
#[derive(Clone, Default)]
pub struct AcceptedLeg {
    pub call_leg: Option<Url>,
    pub keep_alive: Option<Duration>,
}

impl std::fmt::Debug for AcceptedLeg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcceptedLeg")
            .field("call_leg", &self.call_leg.is_some())
            .field("keep_alive", &self.keep_alive)
            .finish()
    }
}

impl AcceptedLeg {
    /// Where to hang up: the leg's `/end`, the same guess placed calls use.
    pub fn end_url(&self) -> Option<Url> {
        self.call_leg.as_ref().map(leg_end_url)
    }

    pub fn keep_alive(&self) -> Option<KeepAlive> {
        KeepAlive::for_leg(self.call_leg.as_ref(), self.keep_alive)
    }
}

/// The leg from an acceptance answer: the web client's
/// `callAcceptanceAcknowledgement`, or, for the inline (ost) route whose
/// answer no capture shows, the same fields at the top level.
pub fn parse_accepted_leg(body: &Value) -> AcceptedLeg {
    let ack = body.get("callAcceptanceAcknowledgement").unwrap_or(body);
    AcceptedLeg {
        call_leg: link(ack, "/links/callLeg"),
        keep_alive: keep_alive_interval(ack),
    }
}

/// Body of the POST to a [`Negotiation`]'s `mediaAnswer` link, in the web
/// client's shape.
pub fn negotiation_answer_body(
    caller: &Caller,
    callbacks: &Callbacks,
    sdp_answer: &str,
    video: bool,
) -> Value {
    json!({
        "mediaAnswer": {
            "callModalities": modalities(video),
            "sender": caller.as_participant(&callbacks.endpoint_id),
            "links": { "mediaAcknowledgement": callbacks.link("call/mediaAcknowledgement/") },
            "clientContentForMediaController": media_controller_links(callbacks),
            "mediaContent": media_content(caller, sdp_answer),
        },
        "debugContent": { "callId": caller.chain_id, "endpointId": callbacks.endpoint_id },
    })
}

/// Body that turns a ringing call down. No capture shows one: this mirrors
/// the `sessionRejection` Teams sends us when a callee declines (#66).
pub fn rejection_body() -> Value {
    json!({
        "sessionRejection": {
            "reason": "declined",
            "code": DECLINE_CODE,
            "subCode": 0,
            "phrase": "Declined",
        },
    })
}

fn media_controller_links(callbacks: &Callbacks) -> Value {
    json!({
        "controlVideoStreaming": callbacks.link("call/controlVideoStreaming/"),
        "csrcInfo": callbacks.link("call/csrcInfo/"),
    })
}

/// Media the far end sent over `call/mediaRenegotiation/`, waiting for our
/// answer at `media_answer`. After an answered call is accepted, the
/// caller's media arrives this way, and again whenever it changes.
#[derive(Clone)]
pub struct Negotiation {
    pub sdp_offer: String,
    pub media_answer: Option<Url>,
    pub video: bool,
}

impl std::fmt::Debug for Negotiation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Negotiation")
            .field("media_answer", &self.media_answer.is_some())
            .field("video", &self.video)
            .finish_non_exhaustive()
    }
}

/// A push to one of our [`Callbacks`] paths.
#[derive(Debug, Clone)]
pub enum CallSignal {
    Accepted(Box<Acceptance>),
    Negotiation(Box<Negotiation>),
    Rejected(CallEnd),
    Ended(CallEnd),
    /// Something we don't act on yet; only its top-level field names.
    Other(Vec<String>),
}

/// Reads a callback push body.
pub fn parse_call_signal(body: &Value) -> Option<CallSignal> {
    let object = body.as_object()?;
    if let Some(rejection) = body.get("sessionRejection") {
        return Some(CallSignal::Rejected(CallEnd::from(rejection)));
    }
    if let Some(end) = body.get("callEnd") {
        return Some(CallSignal::Ended(CallEnd::from(end)));
    }
    if let Some(negotiation) = body.get("mediaNegotiation")
        && let Some(sdp) = negotiation
            .pointer("/mediaContent/blob")
            .and_then(Value::as_str)
    {
        return Some(CallSignal::Negotiation(Box::new(Negotiation {
            sdp_offer: sdp.to_string(),
            media_answer: link(negotiation, "/links/mediaAnswer"),
            video: offers_video(negotiation),
        })));
    }
    let sdp = body
        .pointer("/callAcceptance/mediaContent/blob")
        .or_else(|| body.pointer("/mediaAnswer/mediaContent/blob"))
        .or_else(|| body.pointer("/mediaContent/blob"))
        .and_then(Value::as_str);
    let accepted = body.get("callAcceptance").is_some();
    if sdp.is_some() || accepted {
        let base = if accepted {
            "/callAcceptance/links"
        } else {
            "/links"
        };
        return Some(CallSignal::Accepted(Box::new(Acceptance {
            sdp_answer: sdp.map(str::to_string),
            call_leg: link(body, &format!("{base}/callLeg")),
            end: link(body, &format!("{base}/end")),
            keep_alive: keep_alive_interval(body.get("callAcceptance").unwrap_or(body)),
        })));
    }
    Some(CallSignal::Other(object.keys().cloned().collect()))
}

/// A callback push is one whose path runs through `/callAgent/`.
pub(crate) fn is_callback_url(url: &str) -> bool {
    url.contains("/callAgent/")
}

/// TURN credentials from FlightProxy's relay token answer.
pub fn parse_relay_config(body: &Value) -> Result<RelayConfig> {
    let entry = body
        .get("TurnServerCredentials")
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .unwrap_or(body);
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| entry.get(*k).and_then(Value::as_str))
            .map(str::to_string)
    };
    let missing = |field| CoreError::MissingField {
        url: "relay token".into(),
        field,
    };
    let username = text(&["username"]).ok_or_else(|| missing("username"))?;
    let credential = text(&["credential", "password"]).ok_or_else(|| missing("credential"))?;
    let ttl = entry
        .get("ttl")
        .and_then(Value::as_u64)
        .and_then(|t| u32::try_from(t).ok())
        .unwrap_or(DEFAULT_RELAY_TTL_SECS);
    let mut servers: Vec<TurnServer> = entry
        .get("urls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(parse_turn_url)
        .collect();
    if servers.is_empty() {
        servers.push(TurnServer {
            host: DEFAULT_TURN_HOST.into(),
            port: DEFAULT_TURN_PORT,
            transport: TurnTransport::Udp,
        });
    }
    Ok(RelayConfig {
        servers,
        username,
        credential,
        ttl,
    })
}

/// Which token a request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Auth {
    /// IC3 bearer token, for the conversation service.
    Bearer,
    /// Skype token, for the call links Teams hands out.
    Skype,
}

const FLIGHTPROXY_HOST: &str = "api.flightproxy.teams.microsoft.com";

fn is_flightproxy(url: &Url) -> bool {
    url.host_str() == Some(FLIGHTPROXY_HOST)
}

/// The token to send to a call link first: the Skype token anywhere but
/// FlightProxy, and there whichever worked last, the bearer token until then.
fn link_auth(url: &Url, remembered: Option<Auth>) -> Auth {
    if !is_flightproxy(url) {
        return Auth::Skype;
    }
    remembered.unwrap_or(Auth::Bearer)
}

/// One request to Teams: what, where, and the call it is about.
struct Outgoing<'a> {
    method: reqwest::Method,
    url: &'a Url,
    body: &'a Value,
    /// The call's chain id; requests about no particular call use the
    /// client's own.
    chain: Option<&'a str>,
}

impl<'a> Outgoing<'a> {
    fn post(url: &'a Url, body: &'a Value, chain: Option<&'a str>) -> Self {
        Self {
            method: reqwest::Method::POST,
            url,
            body,
            chain,
        }
    }
}

/// Calls over a signed-in [`TeamsClient`]. Requests go through their own
/// HTTP client that never follows redirects, so a token can't be carried
/// to a host this module didn't check.
pub struct TeamsCalls {
    client: Arc<TeamsClient>,
    http: reqwest::Client,
    chain_id: String,
    /// The token FlightProxy's call links accepted last, once one has.
    link_auth: std::sync::Mutex<Option<Auth>>,
    #[cfg(test)]
    reroute: Option<Reroute>,
}

/// Sends what would go to Teams to a fake server on loopback instead, after
/// every check ran on the real URL. Exists only in test builds.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct Reroute {
    pub(crate) to: std::net::SocketAddr,
    /// Stands in for the tenant's authz answer, where `epconv` comes from.
    pub(crate) region_gtms: Value,
}

/// Names the host a rerouted request was meant for, so a fake server can
/// tell which host would have received the token.
#[cfg(test)]
pub(crate) const REROUTED_HOST: &str = "x-snak-test-host";

impl TeamsCalls {
    pub fn new(client: Arc<TeamsClient>) -> Result<Self> {
        look_up_system_locale();
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HTTP_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            http,
            chain_id: random_uuid(),
            link_auth: std::sync::Mutex::new(None),
            #[cfg(test)]
            reroute: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn rerouted(client: Arc<TeamsClient>, reroute: Reroute) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HTTP_TIMEOUT)
            .no_proxy()
            .build()?;
        Ok(Self {
            http,
            reroute: Some(reroute),
            ..Self::new(client)?
        })
    }

    async fn region_gtms(&self) -> Result<Value> {
        #[cfg(test)]
        if let Some(reroute) = &self.reroute {
            return Ok(reroute.region_gtms.clone());
        }
        self.client.region_gtms().await
    }

    /// The signed-in user as a caller.
    pub fn caller(&self) -> Caller {
        let me = self.client.me();
        Caller::new(
            format!("8:orgid:{}", me.id),
            me.display_name.clone().unwrap_or_default(),
        )
    }

    async fn send(&self, out: &Outgoing<'_>, auth: Auth, token: &str) -> Result<reqwest::Response> {
        let region = self.client.region().to_string();
        let url = out.url;
        let request = self
            .http
            .request(out.method.clone(), self.destination(url))
            .header("Content-Type", "application/json")
            .header(
                "x-microsoft-skype-chain-id",
                out.chain.unwrap_or(&self.chain_id),
            )
            .header("x-microsoft-skype-message-id", random_uuid())
            .header("x-microsoft-skype-client", SKYPE_CLIENT)
            .header("Referer", TEAMS_REFERER)
            .header("ms-teams-region", &region)
            .header("ms-teams-ring", TEAMS_RING)
            .header("x-ms-migration", MIGRATION)
            .json(out.body);
        let request = match self.client.partition() {
            Some(partition) => request.header("ms-teams-partition", partition),
            None => request,
        };
        #[cfg(test)]
        let request = request.header(REROUTED_HOST, url.host_str().unwrap_or_default());
        let request = match auth {
            Auth::Bearer => request.bearer_auth(token),
            Auth::Skype => request.header("X-Skypetoken", token),
        };
        Ok(request.send().await.map_err(|e| e.without_url())?)
    }

    /// Where a request for `url` goes: `url` itself, except in tests that
    /// reroute to a fake server.
    fn destination(&self, url: &Url) -> Url {
        #[cfg(test)]
        if let Some(reroute) = &self.reroute {
            let mut local = url.clone();
            let moved = local
                .set_scheme("http")
                .and_then(|()| local.set_ip_host(reroute.to.ip()))
                .and_then(|()| local.set_port(Some(reroute.to.port())));
            assert!(moved.is_ok(), "a rerouted request stays on loopback");
            return local;
        }
        url.clone()
    }

    /// POSTs with `auth`, refreshing the token once if it was refused.
    async fn post(&self, url: &Url, auth: Auth, body: &Value) -> Result<reqwest::Response> {
        self.request(&Outgoing::post(url, body, None), auth).await
    }

    /// Sends `out` with `auth`, refreshing the token once if it was refused.
    async fn request(&self, out: &Outgoing<'_>, auth: Auth) -> Result<reqwest::Response> {
        let token = self.token(auth).await?;
        let res = self.send(out, auth, &token).await?;
        if res.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(res);
        }
        self.forget(auth, &token).await;
        let token = self.token(auth).await?;
        self.send(out, auth, &token).await
    }

    async fn token(&self, auth: Auth) -> Result<String> {
        match auth {
            Auth::Bearer => self.client.token(scope::CHAT).await,
            Auth::Skype => self.client.skype_token().await,
        }
    }

    async fn forget(&self, auth: Auth, rejected: &str) {
        match auth {
            Auth::Bearer => self.client.forget_token(scope::CHAT, rejected).await,
            Auth::Skype => self.client.forget_skype_token_if(rejected).await,
        }
    }

    async fn post_ok(&self, out: &Outgoing<'_>, auth: Auth) -> Result<()> {
        let url = out.url;
        let res = self.request(out, auth).await?;
        let _: Value = decode(res, url.path()).await?;
        Ok(())
    }

    /// Places a call: one `epconv` POST that joins with `sdp_offer` and,
    /// for a person, invites them. The sound test bot is added with
    /// [`Self::invite`] once Teams accepts. Events arrive as
    /// [`CallSignal`]s.
    pub async fn place_call(
        &self,
        caller: &Caller,
        session: &PushSession,
        callee: &Callee,
        callee_name: &str,
        sdp_offer: &str,
    ) -> Result<PlacedCall> {
        let gtms = self.region_gtms().await?;
        let epconv = epconv_url(&gtms).ok_or(CoreError::MissingField {
            url: "authz".into(),
            field: "regionGtms.calling_conversationServiceUrl",
        })?;
        let epconv = trusted(&epconv)?;
        let callbacks = Callbacks::new(session);
        let body = place_call_body(caller, &callbacks, callee, callee_name, sdp_offer);
        let res = self
            .request(
                &Outgoing::post(&epconv, &body, Some(&caller.chain_id)),
                Auth::Bearer,
            )
            .await?;
        let location = res
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let answer: Value = decode(res, epconv.path()).await?;
        let placed = parse_placed_call(&answer, location.as_deref())?;
        tracing::debug!("call placed");
        Ok(placed)
    }

    /// Adds `callee` to a placed call's conversation: the epconv answer's
    /// `addParticipantAndModality` link, else the controller's `/add`, which
    /// the web client's link is.
    pub async fn invite(
        &self,
        caller: &Caller,
        session: &PushSession,
        placed: &PlacedCall,
        callee: &Callee,
    ) -> Result<()> {
        let add = placed
            .add_participant
            .clone()
            .unwrap_or_else(|| add_url(&placed.conversation_controller));
        let body = invite_body(caller, &Callbacks::new(session), callee);
        self.post_ok(
            &Outgoing::post(&add, &body, Some(&caller.chain_id)),
            Auth::Bearer,
        )
        .await
    }

    /// Leaves a call's conversation: `cancelled` calls off a placed call
    /// the callee hasn't answered, so it stops ringing.
    pub async fn leave(&self, leave: &Leave, cancelled: bool) -> Result<()> {
        let body = leave.body(cancelled);
        self.post_link(&Outgoing::post(&leave.url, &body, Some(&leave.chain_id)))
            .await?;
        Ok(())
    }

    fn remembered_link_auth(&self) -> Option<Auth> {
        *self.link_auth.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn remember_link_auth(&self, auth: Auth) {
        *self.link_auth.lock().unwrap_or_else(|e| e.into_inner()) = Some(auth);
    }

    /// POSTs to a call link Teams handed out. The bearer token goes only to
    /// FlightProxy, which fronts the conversation service that takes it;
    /// other hosts get the Skype token. Which one FlightProxy's call links
    /// want is unknown (captures strip it), so the bearer token is tried
    /// once, without refreshing, and a 401 falls back to the Skype token.
    /// Whatever works is remembered. A 403 is not retried: these POSTs
    /// change state.
    async fn post_link(&self, out: &Outgoing<'_>) -> Result<Value> {
        let url = out.url;
        let auth = link_auth(url, self.remembered_link_auth());
        if auth == Auth::Skype {
            let res = self.request(out, Auth::Skype).await?;
            let answer = decode(res, url.path()).await?;
            if is_flightproxy(url) {
                self.remember_link_auth(Auth::Skype);
            }
            return Ok(answer);
        }
        let token = self.token(Auth::Bearer).await?;
        let res = self.send(out, Auth::Bearer, &token).await?;
        let refused = res.status() == reqwest::StatusCode::UNAUTHORIZED;
        if !refused {
            let answer = decode(res, url.path()).await?;
            self.remember_link_auth(Auth::Bearer);
            return Ok(answer);
        }
        if self.remembered_link_auth() == Some(Auth::Bearer) {
            self.forget(Auth::Bearer, &token).await;
            let token = self.token(Auth::Bearer).await?;
            let res = self.send(out, Auth::Bearer, &token).await?;
            return decode(res, url.path()).await;
        }
        tracing::debug!("call link refused the bearer token; trying the Skype token");
        let res = self.request(out, Auth::Skype).await?;
        let answer = decode(res, url.path()).await?;
        self.remember_link_auth(Auth::Skype);
        Ok(answer)
    }

    /// Answers an incoming call that carried its offer inline: the SDP
    /// answer first, then the acceptance (ost's order).
    pub async fn answer(
        &self,
        media_answer: Option<&Url>,
        acceptance: Option<&Url>,
        sdp_answer: &str,
        video: bool,
        chain: &str,
    ) -> Result<AcceptedLeg> {
        let missing = |field| CoreError::MissingField {
            url: "call notification".into(),
            field,
        };
        let media_answer = media_answer.ok_or_else(|| missing("links.mediaAnswer"))?;
        let body = media_answer_body(sdp_answer);
        self.post_link(&Outgoing::post(media_answer, &body, Some(chain)))
            .await?;
        let acceptance = acceptance.ok_or_else(|| missing("links.acceptance"))?;
        let body = acceptance_body(video, true);
        let answer = self
            .post_link(&Outgoing::post(acceptance, &body, Some(chain)))
            .await?;
        Ok(parse_accepted_leg(&answer))
    }

    /// Attaches to a ringing call, so it can be accepted from here.
    pub async fn attach(
        &self,
        caller: &Caller,
        session: &PushSession,
        offer: &IncomingOffer,
    ) -> Result<AttachedCall> {
        let attach = offer.links.attach.as_ref().ok_or(CoreError::MissingField {
            url: "call notification".into(),
            field: "links.attach",
        })?;
        let callbacks = Callbacks::new(session);
        let body = attach_body(caller, &callbacks, offer.conversation_controller.as_ref());
        let answer = self
            .post_link(&Outgoing::post(attach, &body, Some(&caller.chain_id)))
            .await?;
        let attached = parse_attached_call(&answer).ok_or(CoreError::MissingField {
            url: "attach".into(),
            field: "callInvitation",
        })?;
        tracing::debug!(?attached, "call: attached");
        Ok(attached)
    }

    /// Tells the conversation a call joined whether we are muted.
    pub async fn update_endpoint_state(
        &self,
        caller: &Caller,
        session: &PushSession,
        url: &Url,
        muted: bool,
    ) -> Result<()> {
        let callbacks = Callbacks::new(session);
        let body = endpoint_state_body(caller, &callbacks, muted);
        self.post_link(&Outgoing::post(url, &body, Some(&caller.chain_id)))
            .await?;
        Ok(())
    }

    /// Tells the conversation a call joined what our endpoint can do.
    pub async fn update_endpoint_metadata(
        &self,
        caller: &Caller,
        session: &PushSession,
        url: &Url,
    ) -> Result<()> {
        let callbacks = Callbacks::new(session);
        let body = endpoint_metadata_body(caller, &callbacks);
        self.post_link(&Outgoing {
            method: reqwest::Method::PUT,
            ..Outgoing::post(url, &body, Some(&caller.chain_id))
        })
        .await?;
        Ok(())
    }

    /// Accepts an attached call with our own SDP offer; the caller's media
    /// follows as a [`CallSignal::Negotiation`].
    pub async fn accept_with_offer(
        &self,
        caller: &Caller,
        session: &PushSession,
        attached: &AttachedCall,
        sdp_offer: &str,
        video: bool,
    ) -> Result<AcceptedLeg> {
        let acceptance = attached
            .acceptance
            .as_ref()
            .ok_or(CoreError::MissingField {
                url: "attach".into(),
                field: "callInvitation.links.acceptance",
            })?;
        let callbacks = Callbacks::new(session);
        let body = call_acceptance_body(caller, &callbacks, sdp_offer, video);
        let answer = self
            .post_link(&Outgoing::post(acceptance, &body, Some(&caller.chain_id)))
            .await?;
        let leg = parse_accepted_leg(&answer);
        tracing::debug!(?leg, "call: accepted here");
        Ok(leg)
    }

    /// Answers the far end's [`Negotiation`].
    pub async fn answer_negotiation(
        &self,
        caller: &Caller,
        session: &PushSession,
        media_answer: &Url,
        sdp_answer: &str,
        video: bool,
    ) -> Result<()> {
        let callbacks = Callbacks::new(session);
        let body = negotiation_answer_body(caller, &callbacks, sdp_answer, video);
        self.post_link(&Outgoing::post(media_answer, &body, Some(&caller.chain_id)))
            .await?;
        Ok(())
    }

    /// Tells the caller this endpoint rings, through a `progress` link.
    pub async fn ringing(
        &self,
        caller: &Caller,
        session: &PushSession,
        progress: &Url,
    ) -> Result<()> {
        let callbacks = Callbacks::new(session);
        let body = progress_body(caller, &callbacks);
        self.post_link(&Outgoing::post(progress, &body, Some(&caller.chain_id)))
            .await?;
        Ok(())
    }

    /// Tells Teams an active call is still up.
    pub async fn keep_alive(&self, keep_alive: &KeepAlive, chain: &str) -> Result<()> {
        let body = keep_alive_body();
        self.post_link(&Outgoing::post(&keep_alive.call_leg, &body, Some(chain)))
            .await?;
        Ok(())
    }

    /// Turns a ringing call down through its `reject` link.
    pub async fn reject(&self, reject: &Url, chain: &str) -> Result<()> {
        let body = rejection_body();
        self.post_link(&Outgoing::post(reject, &body, Some(chain)))
            .await?;
        Ok(())
    }

    /// Hangs up through an `end` link.
    pub async fn hang_up(&self, end: &Url, chain: &str) -> Result<()> {
        let body = json!({});
        self.post_link(&Outgoing::post(end, &body, Some(chain)))
            .await?;
        Ok(())
    }

    /// TURN credentials for relay candidates.
    pub async fn relay_credentials(&self) -> Result<RelayConfig> {
        let url = trusted(RELAY_TOKEN_URL)?;
        let res = self.post(&url, Auth::Skype, &json!({})).await?;
        let body: Value = decode(res, url.path()).await?;
        parse_relay_config(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SURL: &str = "https://pub.trouter.teams.microsoft.com:3443/v4/f/session/";

    fn callbacks() -> Callbacks {
        Callbacks::from_parts(SURL, "endpoint-1")
    }

    fn caller() -> Caller {
        Caller {
            mri: "8:orgid:00000000-0000-0000-0000-00000000000a".into(),
            display_name: "Test User".into(),
            participant_id: "participant-1".into(),
            chain_id: "call-1".into(),
            media_leg_id: "0123456789ABCDEF0123456789ABCDEF".into(),
        }
    }

    fn person(video: bool) -> Callee {
        Callee::Person {
            mri: "8:orgid:00000000-0000-0000-0000-00000000000b".into(),
            thread_id: "19:a_b@unq.gbl.spaces".into(),
            video,
        }
    }

    #[test]
    fn callback_links_sit_under_the_session_with_a_stable_hash() {
        let link = callbacks().link("call/end/");
        assert!(link.starts_with(
            "https://pub.trouter.teams.microsoft.com:3443/v4/f/session/callAgent/endpoint-1/"
        ));
        assert!(link.ends_with("/call/end/"));
        assert_eq!(link, callbacks().link("call/end/"));
        assert_ne!(link, callbacks().link("call/progress/"));
        let hash = link.rsplit('/').nth(3).unwrap_or_default();
        assert_eq!(hash.len(), 8);
        assert!(is_callback_url(&link));
    }

    #[test]
    fn echo_call_is_a_test_call_that_does_not_ring() {
        let body = place_call_body(
            &caller(),
            &callbacks(),
            &Callee::EchoBot,
            "Sound test",
            "v=0",
        );
        assert_eq!(
            body["conversationRequest"]["scenario"],
            "UserInitiatedTestCall"
        );
        assert!(body.get("scenario").is_none());
        assert_eq!(body["conversationRequest"]["suppressDialout"], true);
        assert!(
            body["groupChat"].is_null(),
            "the bot's thread goes with /add"
        );
        let thread = |add: Value| add["groupChat"]["threadId"].as_str().map(str::to_string);
        let first = thread(invite_body(&caller(), &callbacks(), &Callee::EchoBot));
        let second = thread(invite_body(&caller(), &callbacks(), &Callee::EchoBot));
        assert!(
            first.as_deref().is_some_and(
                |t| t.starts_with("19:preview-") && t.len() == "19:preview-".len() + 36
            )
        );
        assert_ne!(first, second, "each sound test names a fresh preview chat");
        assert!(Callee::EchoBot.added_once_accepted());
        assert!(!person(false).added_once_accepted());
    }

    #[test]
    fn a_placed_calls_offer_names_our_media_leg_like_an_acceptance_does() {
        let body = place_call_body(
            &caller(),
            &callbacks(),
            &Callee::EchoBot,
            "Sound test",
            "v=0",
        );
        let media = &body["callInvitation"]["mediaContent"];
        assert_eq!(media["mediaLegId"], caller().media_leg_id);
        assert!(media["clientLocation"].is_string());
        assert_eq!(
            media["applyChannelParameters"]["multiChannelParameter"]["mids"],
            json!(["*"])
        );
        assert_eq!(body["endpointState"]["endpointStateSequenceNumber"], 1);
        assert_eq!(body["debugContent"], json!({ "ecsEtag": "\"0\"" }));
        assert!(body.get("participantPropertyBag").is_none());
    }

    #[test]
    fn call_to_a_person_rings_and_carries_the_offer() {
        let body = place_call_body(&caller(), &callbacks(), &person(false), "Maja", "v=0 offer");
        assert!(body["conversationRequest"].get("scenario").is_none());
        assert_eq!(
            body["participants"]["to"],
            json!([{ "id": "8:orgid:00000000-0000-0000-0000-00000000000b", "displayName": "Maja" }]),
            "a person is invited in the epconv, with no /add"
        );
        assert_eq!(body["callInvitation"]["callModalities"], json!(["Audio"]));
        let video = place_call_body(&caller(), &callbacks(), &person(true), "Maja", "v=0");
        assert_eq!(
            video["callInvitation"]["callModalities"],
            json!(["Audio", "Video"])
        );
        assert_eq!(body["conversationRequest"]["suppressDialout"], false);
        assert_eq!(body["groupChat"]["threadId"], "19:a_b@unq.gbl.spaces");
        assert_eq!(body["callInvitation"]["mediaContent"]["blob"], "v=0 offer");
        assert_eq!(
            body["callInvitation"]["mediaContent"]["contentType"],
            SDP_CONTENT_TYPE
        );
        assert_eq!(body["participants"]["from"]["endpointId"], "endpoint-1");
        for name in CONVERSATION_LINKS {
            assert!(
                body["conversationRequest"]["links"][name].is_string(),
                "{name}"
            );
        }
    }

    #[test]
    fn the_sound_test_bot_is_added_by_its_id() {
        let echo = invite_body(&caller(), &callbacks(), &Callee::EchoBot);
        assert_eq!(echo["participants"]["to"][0]["id"], ECHO_BOT_MRI);
        assert_eq!(echo["participantInvitationData"], json!({}));
    }

    #[test]
    fn an_acceptance_is_acknowledged_with_the_calls_callbacks() {
        let body = acceptance_acknowledgement_body(&callbacks());
        let links = &body["callAcceptanceAcknowledgement"]["links"];
        for name in ACCEPTANCE_LINKS {
            assert_eq!(
                links[name],
                callbacks().link(&format!("call/{name}/")),
                "{name}"
            );
        }
        assert_eq!(
            links["updateMediaDescriptions"],
            callbacks().link("call/updateMediaDescriptions")
        );
    }

    #[test]
    fn media_answer_and_acceptance_bodies() {
        assert_eq!(
            media_answer_body("v=0"),
            json!({ "mediaContent": { "blob": "v=0", "contentType": SDP_CONTENT_TYPE } })
        );
        assert_eq!(
            acceptance_body(true, true)["acceptedCallModalities"],
            json!(["Audio", "Video"])
        );
    }

    #[test]
    fn add_and_end_urls_keep_the_query() {
        let controller = trusted("https://api.cc.skype.com/conv/abc?i=1").unwrap();
        assert_eq!(
            add_url(&controller).as_str(),
            "https://api.cc.skype.com/conv/abc/add?i=1"
        );
        let leg = trusted("https://api.cc.skype.com/leg/x/?i=2").unwrap();
        assert_eq!(
            leg_end_url(&leg).as_str(),
            "https://api.cc.skype.com/leg/x/end?i=2"
        );
    }

    #[test]
    fn epconv_url_prefers_the_conversation_service() {
        let direct =
            json!({ "calling_conversationServiceUrl": "https://a.cc.skype.com/api/v2/epconv" });
        assert_eq!(
            epconv_url(&direct).as_deref(),
            Some("https://a.cc.skype.com/api/v2/epconv")
        );
        let derived = json!({ "calling_potentialCallRequestUrl": "https://b.cc.skype.com/api/v2/cc/v1/potentialcall" });
        assert_eq!(
            epconv_url(&derived).as_deref(),
            Some("https://b.cc.skype.com/api/v2/epconv")
        );
        assert_eq!(epconv_url(&json!({})), None);
    }

    #[test]
    fn placed_call_comes_from_the_body_or_the_location_header() {
        let body = json!({
            "conversationController": "https://cc.skype.com/conv/1",
            "links": {
                "addParticipantAndModality": "https://cc.skype.com/conv/1/add",
                "updateEndpointMetadata": "https://cc.skype.com/conv/1/updateEndpointMetadata",
            }
        });
        let placed = parse_placed_call(&body, None).unwrap();
        assert_eq!(
            placed.conversation_controller.as_str(),
            "https://cc.skype.com/conv/1"
        );
        assert!(placed.add_participant.is_some());
        assert!(placed.update_endpoint_metadata.is_some());
        let from_header =
            parse_placed_call(&json!({}), Some("https://cc.skype.com/conv/2")).unwrap();
        assert_eq!(
            from_header.conversation_controller.as_str(),
            "https://cc.skype.com/conv/2"
        );
        assert!(parse_placed_call(&json!({}), None).is_err());
    }

    #[test]
    fn links_outside_microsoft_are_refused() {
        for bad in [
            "http://cc.skype.com/conv/1",
            "https://cc.skype.com.evil.example/conv/1",
            "https://evil.example/conv/1",
        ] {
            assert!(
                parse_placed_call(&json!({ "conversationController": bad }), None).is_err(),
                "{bad}"
            );
        }
        let body = json!({ "callAcceptance": { "links": { "end": "https://evil.example/end" } } });
        let Some(CallSignal::Accepted(acceptance)) = parse_call_signal(&body) else {
            panic!("acceptance");
        };
        assert!(acceptance.end.is_none());
    }

    #[test]
    fn web_client_incoming_push_has_links_but_no_offer() {
        let payload = json!({
            "callNotification": {
                "links": {
                    "attach": "https://api.cc.skype.com/call/attach",
                    "mediaAnswer": "https://api.cc.skype.com/call/mediaAnswer",
                    "progress": "https://api.cc.skype.com/call/progress",
                    "reject": "https://api.cc.skype.com/call/reject",
                    "udpTransport": "x"
                },
                "mediaContent": null
            }
        });
        let offer = parse_incoming_offer("call-1", &payload).unwrap();
        assert!(offer.links.attach.is_some());
        assert!(offer.links.reject.is_some());
        assert!(offer.links.acceptance.is_none());
        assert!(offer.sdp_offer.is_none());
        assert!(!offer.video);
    }

    #[test]
    fn ost_incoming_push_carries_the_offer_and_modalities() {
        let payload = json!({
            "callInvitation": {
                "callModalities": ["Audio", "video"],
                "links": {
                    "acceptance": "https://api.cc.skype.com/a",
                    "end": "https://api.cc.skype.com/e",
                    "mediaAnswer": "https://api.cc.skype.com/m"
                },
                "mediaContent": { "blob": "v=0", "contentType": "application/sdp" }
            }
        });
        let offer = parse_incoming_offer("call-2", &payload).unwrap();
        assert_eq!(offer.sdp_offer.as_deref(), Some("v=0"));
        assert!(offer.video);
        assert!(offer.links.acceptance.is_some());
        assert!(offer.links.end.is_some());
        assert!(parse_incoming_offer("x", &json!({ "other": 1 })).is_none());
    }

    #[test]
    fn call_signals_rejection_end_acceptance_and_other() {
        let rejected = parse_call_signal(&json!({
            "sessionRejection": { "code": 480, "subCode": 10037, "phrase": "Temporarily Unavailable" }
        }));
        assert!(matches!(
            rejected,
            Some(CallSignal::Rejected(CallEnd {
                code: 480,
                sub_code: 10037,
                ..
            }))
        ));
        let ended = parse_call_signal(&json!({ "callEnd": { "code": 0, "phrase": "Bye" } }));
        assert!(matches!(
            ended,
            Some(CallSignal::Ended(CallEnd { code: 0, .. }))
        ));

        let accepted = parse_call_signal(&json!({
            "callAcceptance": {
                "mediaContent": { "blob": "v=0 answer" },
                "links": {
                    "acknowledgement": "https://api.cc.skype.com/ack",
                    "callLeg": "https://api.cc.skype.com/leg/1"
                }
            }
        }));
        let Some(CallSignal::Accepted(acceptance)) = accepted else {
            panic!("acceptance");
        };
        assert_eq!(acceptance.sdp_answer.as_deref(), Some("v=0 answer"));
        assert_eq!(
            acceptance.end_url().map(|u| u.to_string()).as_deref(),
            Some("https://api.cc.skype.com/leg/1/end")
        );

        let media_answer = parse_call_signal(&json!({
            "mediaContent": { "blob": "v=0" },
            "links": { "end": "https://api.cc.skype.com/end" }
        }));
        assert!(matches!(media_answer, Some(CallSignal::Accepted(a)) if a.end.is_some()));

        let other = parse_call_signal(&json!({ "rosterUpdate": {} }));
        assert!(matches!(other, Some(CallSignal::Other(keys)) if keys == ["rosterUpdate"]));
        assert!(parse_call_signal(&json!("text")).is_none());
    }

    #[test]
    fn relay_config_in_both_shapes() {
        let plain = parse_relay_config(&json!({
            "username": "u", "credential": "c", "ttl": 60,
            "urls": ["turn:relay.example:3478?transport=udp", "not a url"]
        }))
        .unwrap();
        assert_eq!(plain.username, "u");
        assert_eq!(plain.ttl, 60);
        assert_eq!(plain.servers.len(), 1);
        assert_eq!(plain.servers[0].host, "relay.example");

        let teams = parse_relay_config(&json!({
            "TurnServerCredentials": [{ "username": "u2", "password": "p2" }]
        }))
        .unwrap();
        assert_eq!(teams.credential, "p2");
        assert_eq!(teams.ttl, DEFAULT_RELAY_TTL_SECS);
        assert_eq!(teams.servers[0].host, DEFAULT_TURN_HOST);

        assert!(parse_relay_config(&json!({ "unexpected": true })).is_err());
        assert!(parse_relay_config(&json!({ "username": "u" })).is_err());
    }

    #[test]
    fn debug_output_hides_links_and_sdp() {
        let offer = parse_incoming_offer(
            "call-3",
            &json!({ "callInvitation": {
                "links": { "acceptance": "https://api.cc.skype.com/secret-path" },
                "mediaContent": { "blob": "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:KEY" }
            }}),
        )
        .unwrap();
        let shown = format!("{offer:?} {:?}", callbacks());
        assert!(!shown.contains("secret-path"));
        assert!(!shown.contains("inline:KEY"));
        assert!(!shown.contains("session"));
    }

    #[test]
    fn web_client_invite_names_its_conversation_and_whether_it_is_a_group() {
        let payload = json!({
            "callNotification": {
                "from": { "id": "8:orgid:caller" },
                "links": { "attach": "https://api.flightproxy.teams.microsoft.com/api/v2/ep/cc.skype.com/cc/v1/forked/1/attach" },
                "mediaContent": null
            },
            "conversationInvitation": {
                "conversationController": "https://api.flightproxy.teams.microsoft.com/api/v2/ep/conv.skype.com/conv/abc",
                "isMultiParty": true
            }
        });
        let offer = parse_incoming_offer("call-4", &payload).unwrap();
        assert!(offer.group);
        assert!(offer.conversation_controller.is_some());
        let one_to_one =
            parse_incoming_offer("call-5", &json!({ "callNotification": {} })).unwrap();
        assert!(!one_to_one.group);
        assert!(one_to_one.conversation_controller.is_none());
    }

    #[test]
    fn attach_sends_our_end_callback_and_joins_the_conversation() {
        let controller = trusted("https://api.flightproxy.teams.microsoft.com/conv/abc").unwrap();
        let body = attach_body(&caller(), &callbacks(), Some(&controller));
        assert_eq!(body["attach"]["requireMediaContent"], false);
        assert!(
            body["attach"]["links"]["end"]
                .as_str()
                .is_some_and(|l| l.ends_with("/call/end/"))
        );
        let join = &body["additionalActions"][0];
        assert_eq!(join["name"], "join");
        assert_eq!(join["url"], controller.as_str());
        assert_eq!(
            join["input"]["participants"]["from"]["endpointId"],
            "endpoint-1"
        );
        for name in ATTACH_CONVERSATION_LINKS {
            assert!(
                join["input"]["conversationRequest"]["links"][name].is_string(),
                "{name}"
            );
        }
        let alone = attach_body(&caller(), &callbacks(), None);
        assert_eq!(alone["additionalActions"], json!([]));
    }

    #[test]
    fn attach_answer_gives_the_links_to_accept_and_refuse() {
        let body = json!({
            "callInvitation": {
                "callModalities": ["audio"],
                "links": {
                    "progress": "https://api.flightproxy.teams.microsoft.com/cc/v1/incoming/1/progress",
                    "mediaAnswer": "https://api.flightproxy.teams.microsoft.com/cc/v1/incoming/1/mediaAnswer",
                    "acceptance": "https://api.flightproxy.teams.microsoft.com/cc/v1/incoming/1/accept",
                    "callController": "https://callcontroller.invalid",
                    "callLeg": "https://api.flightproxy.teams.microsoft.com/cc/v1/incoming/1/reject"
                },
                "mediaContent": null
            }
        });
        let attached = parse_attached_call(&body).unwrap();
        assert!(attached.acceptance.is_some());
        assert!(attached.media_answer.is_some());
        assert!(attached.progress.is_some());
        assert!(
            attached
                .reject
                .as_ref()
                .is_some_and(|u| u.path().ends_with("/reject"))
        );
        assert!(attached.sdp_offer.is_none());
        assert!(!attached.video);
        assert!(parse_attached_call(&json!({})).is_none());
    }

    #[test]
    fn acceptance_carries_our_offer_and_callbacks() {
        let body = call_acceptance_body(&caller(), &callbacks(), "v=0 ours", false);
        let acceptance = &body["callAcceptance"];
        assert_eq!(acceptance["acceptedCallModalities"], json!(["Audio"]));
        assert_eq!(acceptance["mediaContent"]["blob"], "v=0 ours");
        assert_eq!(acceptance["mediaContent"]["contentType"], SDP_CONTENT_TYPE);
        assert_eq!(acceptance["acceptedBy"]["endpointId"], "endpoint-1");
        for name in ACCEPTANCE_LINKS {
            assert!(acceptance["links"][name].is_string(), "{name}");
        }
        assert!(
            acceptance["links"]["mediaRenegotiation"]
                .as_str()
                .is_some_and(|l| l.ends_with("/call/mediaRenegotiation/"))
        );
        assert!(acceptance["links"]["updateMediaDescriptions"].is_string());
    }

    #[test]
    fn accepted_leg_hangs_up_through_its_end() {
        let leg = parse_accepted_leg(&json!({
            "callAcceptanceAcknowledgement": {
                "links": { "callLeg": "https://api.flightproxy.teams.microsoft.com/cc/v1/active/1/a4/2015" },
                "callKeepAliveInterval": 2700
            }
        }));
        assert_eq!(
            leg.end_url().map(|u| u.to_string()).as_deref(),
            Some("https://api.flightproxy.teams.microsoft.com/cc/v1/active/1/a4/2015/end")
        );
        assert!(parse_accepted_leg(&json!({})).end_url().is_none());
    }

    #[test]
    fn an_accepted_leg_is_kept_alive_at_nine_tenths_of_its_interval() {
        let leg = parse_accepted_leg(&json!({
            "callAcceptanceAcknowledgement": {
                "links": { "callLeg": "https://api.flightproxy.teams.microsoft.com/cc/v1/active/1/a4/2015" },
                "callKeepAliveInterval": 100
            }
        }));
        let keep_alive = leg.keep_alive().expect("keep-alive");
        assert_eq!(keep_alive.every, Duration::from_secs(90));
        assert_eq!(
            keep_alive.call_leg.as_str(),
            "https://api.flightproxy.teams.microsoft.com/cc/v1/active/1/a4/2015"
        );
        assert!(!format!("{keep_alive:?}").contains("flightproxy"));
        assert!(parse_accepted_leg(&json!({})).keep_alive().is_none());
    }

    #[test]
    fn a_leg_without_an_interval_gets_the_one_seen_in_captures() {
        let leg = trusted("https://api.cc.skype.com/leg/1").ok();
        let keep_alive = KeepAlive::for_leg(leg.as_ref(), None).expect("keep-alive");
        assert_eq!(keep_alive.every, Duration::from_secs(2_430));
        let zero = KeepAlive::for_leg(leg.as_ref(), Some(Duration::ZERO)).expect("keep-alive");
        assert_eq!(zero.every, Duration::from_secs(2_430));
    }

    #[test]
    fn a_placed_calls_acceptance_names_its_keep_alive() {
        let Some(CallSignal::Accepted(acceptance)) = parse_call_signal(&json!({
            "callAcceptance": {
                "links": { "callLeg": "https://api.cc.skype.com/leg/1" },
                "callKeepAliveInterval": 2700
            }
        })) else {
            panic!("acceptance");
        };
        assert_eq!(acceptance.keep_alive, Some(Duration::from_secs(2700)));
        assert_eq!(
            acceptance.keep_alive().map(|k| k.every),
            Some(Duration::from_secs(2430))
        );
    }

    #[test]
    fn a_ringing_placed_call_is_called_off_by_leaving_its_conversation() {
        let placed = parse_placed_call(
            &json!({
                "conversationController": "https://api.flightproxy.teams.microsoft.com/conv/1",
                "links": { "leave": "https://api.flightproxy.teams.microsoft.com/conv/1/leave?i=1" }
            }),
            None,
        )
        .unwrap();
        let url = placed.leave.clone().unwrap();
        assert_eq!(
            url.as_str(),
            "https://api.flightproxy.teams.microsoft.com/conv/1/leave?i=1"
        );
        let leave = Leave::new(url, &caller(), &callbacks());
        let cancelled = leave.body(true);
        assert_eq!(cancelled["callTransactionEnd"]["code"], CANCEL_CODE);
        assert_eq!(
            cancelled["callTransactionEnd"]["phrase"],
            LOCAL_USER_INITIATED
        );
        assert_eq!(cancelled["conversationTransactionEnd"]["code"], 0);
        assert_eq!(
            cancelled["participants"]["from"]["endpointId"],
            "endpoint-1"
        );
        let hung_up = leave.body(false);
        assert_eq!(hung_up["callTransactionEnd"]["code"], 0);
        assert_eq!(hung_up["conversationTransactionEnd"]["reason"], "noError");
        assert!(!format!("{leave:?}").contains("flightproxy"));

        let unlinked = parse_placed_call(
            &json!({ "conversationController": "https://api.cc.skype.com/conv/2/?q=1" }),
            None,
        )
        .unwrap();
        assert!(unlinked.leave.is_none(), "no guessed leave link");
        let evil = parse_placed_call(
            &json!({
                "conversationController": "https://api.cc.skype.com/conv/3",
                "links": { "leave": "https://evil.example/leave" }
            }),
            None,
        )
        .unwrap();
        assert!(evil.leave.is_none());
    }

    #[test]
    fn attaching_hands_back_the_conversations_leave_link() {
        let attached = parse_attached_call(&json!({
            "callInvitation": { "links": {} },
            "additionalActionResponses": [{
                "url": "https://api.flightproxy.teams.microsoft.com/conv/abc",
                "output": { "links": { "leave": "https://api.flightproxy.teams.microsoft.com/conv/abc/leave" } }
            }]
        }))
        .unwrap();
        assert!(attached.leave.is_some_and(|l| l.path().ends_with("/leave")));
        let without = parse_attached_call(&json!({ "callInvitation": {} })).unwrap();
        assert!(without.leave.is_none());
    }

    #[test]
    fn an_inline_acceptance_answer_names_its_leg_where_it_can() {
        let top = parse_accepted_leg(&json!({
            "links": { "callLeg": "https://api.cc.skype.com/leg/9" },
            "callKeepAliveInterval": 60
        }));
        assert!(top.call_leg.is_some());
        assert_eq!(
            top.keep_alive().map(|k| k.every),
            Some(Duration::from_secs(54))
        );
        assert!(parse_accepted_leg(&Value::Null).call_leg.is_none());
    }

    #[test]
    fn keep_alive_and_ringing_bodies_match_the_web_client() {
        assert_eq!(keep_alive_body(), json!({ "callParticipantUpdate": {} }));
        let progress = progress_body(&caller(), &callbacks());
        assert_eq!(progress["callProgress"]["status"], "ringing");
        assert_eq!(progress["callProgress"]["phrase"], "ringing");
        assert_eq!(
            progress["callProgress"]["sender"]["endpointId"],
            "endpoint-1"
        );
        assert_eq!(
            progress["callProgress"]["sender"]["participantId"],
            "participant-1"
        );
    }

    #[test]
    fn media_renegotiation_is_the_far_ends_media_with_a_place_to_answer() {
        let signal = parse_call_signal(&json!({
            "mediaNegotiation": {
                "sender": null,
                "mediaContent": { "contentType": "application/sdp-ngc-0.5", "blob": "v=0 theirs", "newOffer": false },
                "callModalities": ["audio"],
                "links": {
                    "mediaAnswer": "https://api.flightproxy.teams.microsoft.com/cc/v1/negotiations/1/answer",
                    "rejection": "https://api.flightproxy.teams.microsoft.com/cc/v1/negotiations/1/reject"
                }
            },
            "debugContent": null
        }));
        let Some(CallSignal::Negotiation(negotiation)) = signal else {
            panic!("negotiation");
        };
        assert_eq!(negotiation.sdp_offer, "v=0 theirs");
        assert!(negotiation.media_answer.is_some());
        assert!(!negotiation.video);
        let empty = parse_call_signal(&json!({ "mediaNegotiation": { "mediaContent": null } }));
        assert!(matches!(empty, Some(CallSignal::Other(_))));
        let acknowledged = parse_call_signal(&json!({
            "mediaAcknowledgement": { "code": 200 }, "links": { "callLeg": null }
        }));
        assert!(matches!(acknowledged, Some(CallSignal::Other(_))));
    }

    #[test]
    fn negotiation_answer_and_rejection_bodies() {
        let body = negotiation_answer_body(&caller(), &callbacks(), "v=0 answer", false);
        assert_eq!(body["mediaAnswer"]["mediaContent"]["blob"], "v=0 answer");
        assert_eq!(body["mediaAnswer"]["callModalities"], json!(["Audio"]));
        assert!(
            body["mediaAnswer"]["links"]["mediaAcknowledgement"]
                .as_str()
                .is_some_and(|l| l.ends_with("/call/mediaAcknowledgement/"))
        );
        assert_eq!(rejection_body()["sessionRejection"]["code"], DECLINE_CODE);
        assert_eq!(body["debugContent"]["callId"], "call-1");
        assert_eq!(body["debugContent"]["endpointId"], "endpoint-1");
    }

    #[test]
    fn acceptances_and_answers_name_our_media_leg_and_channel_parameters() {
        let accept = call_acceptance_body(&caller(), &callbacks(), "v=0 ours", false);
        let answer = negotiation_answer_body(&caller(), &callbacks(), "v=0 answer", false);
        for media in [
            &accept["callAcceptance"]["mediaContent"],
            &answer["mediaAnswer"]["mediaContent"],
        ] {
            assert_eq!(media["mediaLegId"], "0123456789ABCDEF0123456789ABCDEF");
            assert!(
                media["clientLocation"]
                    .as_str()
                    .is_some_and(|c| c.len() == 2)
            );
            let channel = &media["applyChannelParameters"]["multiChannelParameter"];
            assert_eq!(channel["mids"], json!(["*"]));
            let parameter: Value = channel["mediaParameter"]
                .as_str()
                .and_then(|p| serde_json::from_str(p).ok())
                .expect("a JSON document");
            assert!(parameter["sendSideBWSeed"]["seedValueBitsPerSec"].is_u64());
        }
    }

    #[test]
    fn a_new_caller_has_a_fresh_media_leg_of_32_upper_case_hex_digits() {
        let one = Caller::new("8:orgid:a".into(), String::new());
        let two = Caller::new("8:orgid:a".into(), String::new());
        assert_eq!(one.media_leg_id.len(), 32);
        assert!(
            one.media_leg_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
        );
        assert_ne!(one.media_leg_id, two.media_leg_id);
        assert_ne!(one.chain_id, two.chain_id);
    }

    #[test]
    fn the_client_location_is_the_locale_country() {
        assert_eq!(locale_country("fr_FR.UTF-8").as_deref(), Some("FR"));
        assert_eq!(locale_country("en-gb").as_deref(), Some("GB"));
        assert_eq!(locale_country("sr_RS@latin").as_deref(), Some("RS"));
        assert_eq!(locale_country("C"), None);
        assert_eq!(locale_country("C.UTF-8"), None);
        assert_eq!(locale_country("zh_Hans_CN"), None);
    }

    #[test]
    fn the_first_locale_variable_set_decides_even_without_a_country() {
        let set = |values: &[Option<&str>]| {
            values
                .iter()
                .map(|v| v.map(str::to_string))
                .collect::<Vec<_>>()
                .into_iter()
        };
        let no_system = || -> Option<String> { panic!("the system locale isn't asked") };
        assert_eq!(
            location_from(set(&[Some("C"), None, Some("fr_FR.UTF-8")]), no_system),
            "US"
        );
        assert_eq!(
            location_from(set(&[Some(""), Some("de_AT"), Some("pt_BR")]), no_system),
            "AT"
        );
        assert_eq!(
            location_from(set(&[None, None, Some("pt_BR")]), no_system),
            "BR"
        );
        assert_eq!(
            location_from(set(&[None, None, None]), || Some("en_NZ".into())),
            "NZ"
        );
        assert_eq!(location_from(set(&[None, None, None]), || None), "US");
    }

    #[test]
    fn endpoint_metadata_names_us_and_what_we_can_do() {
        let body = endpoint_metadata_body(&caller(), &callbacks());
        assert_eq!(
            body["participants"]["from"]["participantId"],
            "participant-1"
        );
        assert_eq!(
            body["endpointMetadata"]["holographicCapabilities"],
            HOLOGRAPHIC_CAPABILITIES
        );
    }

    #[test]
    fn debug_output_of_answering_types_hides_links_and_sdp() {
        let attached = parse_attached_call(&json!({ "callInvitation": {
            "links": { "acceptance": "https://api.cc.skype.com/secret-accept" },
            "mediaContent": { "blob": "inline:KEY" }
        }}))
        .unwrap();
        let negotiation = Negotiation {
            sdp_offer: "inline:KEY".into(),
            media_answer: trusted("https://api.cc.skype.com/secret-answer").ok(),
            video: false,
        };
        let leg = parse_accepted_leg(&json!({ "callAcceptanceAcknowledgement": {
            "links": { "callLeg": "https://api.cc.skype.com/secret-leg" }
        }}));
        let offer = parse_incoming_offer(
            "call-6",
            &json!({ "callNotification": {}, "conversationInvitation": {
                "conversationController": "https://api.cc.skype.com/secret-conv"
            }}),
        )
        .unwrap();
        let shown = format!("{attached:?} {negotiation:?} {leg:?} {offer:?}");
        assert!(!shown.contains("secret"));
        assert!(!shown.contains("inline:KEY"));
    }

    #[test]
    fn the_bearer_token_goes_only_to_flightproxy() {
        let proxy = trusted("https://api.flightproxy.teams.microsoft.com/cc/v1/x/accept").unwrap();
        let other = trusted("https://api.cc.skype.com/cc/v1/x/accept").unwrap();
        assert_eq!(link_auth(&proxy, None), Auth::Bearer);
        assert_eq!(link_auth(&proxy, Some(Auth::Skype)), Auth::Skype);
        assert_eq!(link_auth(&other, None), Auth::Skype);
        assert_eq!(link_auth(&other, Some(Auth::Bearer)), Auth::Skype);
    }

    #[test]
    fn the_caller_name_comes_from_the_invite_and_stays_out_of_debug() {
        let offer = parse_incoming_offer(
            "call-7",
            &json!({ "callNotification": { "from": { "id": "8:orgid:a", "displayName": "Maja Holm" } } }),
        )
        .unwrap();
        assert_eq!(offer.caller_name.as_deref(), Some("Maja Holm"));
        assert!(!format!("{offer:?}").contains("Maja"));
        let unnamed = parse_incoming_offer(
            "call-8",
            &json!({ "callNotification": { "from": { "displayName": "" } } }),
        )
        .unwrap();
        assert!(unnamed.caller_name.is_none());
    }

    #[test]
    fn the_ring_names_the_participant_this_user_answers_as() {
        let named = |payload: Value| parse_incoming_offer("c", &payload).unwrap().participant_id;
        let to = json!({ "callNotification": { "to": { "participantId": "p-1" } },
            "debugContent": { "participantId": "p-2" } });
        assert_eq!(named(to).as_deref(), Some("p-1"));
        let debug = json!({ "callNotification": {}, "debugContent": { "participantId": "p-2" } });
        assert_eq!(named(debug).as_deref(), Some("p-2"));
        let odd = json!({ "callNotification": { "to": { "participantId": "a/b" } } });
        assert_eq!(named(odd), None);
        assert_eq!(named(json!({ "callNotification": {} })), None);
    }

    #[test]
    fn the_mute_state_goes_to_the_joined_conversations_endpoint_state_link() {
        let attached = parse_attached_call(&json!({
            "callInvitation": {},
            "additionalActionResponses": [{ "name": "join", "output": { "links": {
                "updateEndpointState": "https://api.flightproxy.teams.microsoft.com/conv/c/updateEndpointState"
            } } }]
        }))
        .unwrap();
        assert!(attached.update_endpoint_state.is_some());
        let body = endpoint_state_body(&caller(), &callbacks(), true);
        assert_eq!(body["endpointState"]["state"]["isMuted"], true);
        assert_eq!(body["endpointState"]["endpointStateSequenceNumber"], 1);
        assert_eq!(body["from"]["endpointId"], "endpoint-1");
    }
}
