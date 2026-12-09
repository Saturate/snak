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
//! Teams. None of it has been checked against a live call yet (#64).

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
const ECHO_BOT_OID: &str = "cf28171e-fcfd-47e4-a1d6-79460b0b3ca0";

const SKYPE_CLIENT: &str = "SkypeSpaces/1415/teams-cli/TsCallingVersion=2025.49.01.15";
const TEAMS_RING: &str = "general";
const TEAMS_REFERER: &str = "https://teams.microsoft.com/";
const LANGUAGE: &str = "en-US";
const ENDPOINT_CAPABILITIES: u64 = 73_463;
const CLIENT_ENDPOINT_CAPABILITIES: u64 = 9_336_554;
const HOLOGRAPHIC_CAPABILITIES: u64 = 3;
const CAUSE_ID_LEN: usize = 8;

const RELAY_TOKEN_URL: &str = "https://api.flightproxy.teams.microsoft.com/api/v2/ep/relay/token";
const DEFAULT_TURN_HOST: &str = "api.flightproxy.teams.microsoft.com";
const DEFAULT_TURN_PORT: u16 = 3478;
const DEFAULT_RELAY_TTL_SECS: u32 = 3600;

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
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

const CALL_LEG_LINKS: [&str; 22] = [
    "mediaAcknowledgement",
    "rejection",
    "acknowledgement",
    "mediaRenegotiation",
    "replacement",
    "progress",
    "mediaAnswer",
    "newMediaOffer",
    "redirection",
    "balanceUpdate",
    "acceptance",
    "controlVideoStreaming",
    "dominantSpeakerInfo",
    "csrcInfo",
    "end",
    "retargetCompletion",
    "transfer",
    "transferAcceptance",
    "transferCompletion",
    "holdCompletion",
    "resumeCompletion",
    "monitorCompletion",
];

/// The signed-in user as a call participant.
#[derive(Debug, Clone)]
pub struct Caller {
    /// e.g. `8:orgid:<object id>`.
    pub mri: String,
    pub display_name: String,
    /// Fresh per call.
    pub participant_id: String,
}

impl Caller {
    pub fn new(mri: String, display_name: String) -> Self {
        Self {
            mri,
            display_name,
            participant_id: random_uuid(),
        }
    }

    fn object_id(&self) -> &str {
        self.mri.rsplit(':').next().unwrap_or(&self.mri)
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

    fn call_leg_links(&self) -> Value {
        let mut links = named_links(self, "call", &CALL_LEG_LINKS);
        if let Some(map) = links.as_object_mut() {
            map.insert(
                "call".into(),
                Value::String(self.link("call/updateMediaDescriptions")),
            );
        }
        json!({
            "links": links,
            "clientContentForMediaController": {
                "controlVideoStreaming": self.link("call/controlVideoStreaming/"),
                "csrcInfo": self.link("call/csrcInfo/"),
            },
        })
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
    fn thread_id(&self, caller: &Caller) -> String {
        match self {
            Self::EchoBot => echo_thread_id(caller.object_id()),
            Self::Person { thread_id, .. } => thread_id.clone(),
        }
    }

    fn mri(&self) -> &str {
        match self {
            Self::EchoBot => ECHO_BOT_MRI,
            Self::Person { mri, .. } => mri,
        }
    }
}

/// The one-on-one thread between a user and the echo bot.
pub fn echo_thread_id(caller_object_id: &str) -> String {
    format!("19:{caller_object_id}_{ECHO_BOT_OID}@unq.gbl.spaces")
}

fn modalities(video: bool) -> Vec<&'static str> {
    if video {
        vec!["Audio", "Video"]
    } else {
        vec!["Audio"]
    }
}

fn cause_id(message_id: &str) -> &str {
    message_id.get(..CAUSE_ID_LEN).unwrap_or(message_id)
}

/// Body of the single `epconv` POST that creates the conversation and
/// joins it with our SDP offer.
pub fn place_call_body(
    caller: &Caller,
    callbacks: &Callbacks,
    callee: &Callee,
    sdp_offer: &str,
    message_id: &str,
) -> Value {
    let echo = matches!(callee, Callee::EchoBot);
    let mut body = json!({
        "conversationRequest": {
            "conversationType": null,
            "subject": "",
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
        "groupContext": null,
        "groupChat": { "threadId": callee.thread_id(caller), "messageId": null },
        "participants": {
            "from": caller.as_participant(&callbacks.endpoint_id),
            "to": [],
        },
        "capabilities": null,
        "endpointCapabilities": ENDPOINT_CAPABILITIES,
        "clientEndpointCapabilities": CLIENT_ENDPOINT_CAPABILITIES,
        "endpointMetadata": { "holographicCapabilities": HOLOGRAPHIC_CAPABILITIES },
        "meetingInfo": null,
        "endpointState": {
            "endpointStateSequenceNumber": 0,
            "endpointProperties": {
                "additionalEndpointProperties": { "infoShownInReportMode": "FullInformation" },
            },
        },
        "callInvitation": {
            "callModalities": ["Audio", "Video", "ScreenViewer"],
            "replaces": null,
            "transferor": null,
            "links": {
                "progress": callbacks.link("call/progress/"),
                "mediaAnswer": callbacks.link("call/mediaAnswer/"),
                "acceptance": callbacks.link("call/acceptance/"),
                "redirection": callbacks.link("call/redirection/"),
                "end": callbacks.link("call/end/"),
            },
            "clientContentForMediaController": {
                "controlVideoStreaming": callbacks.link("call/controlVideoStreaming/"),
                "csrcInfo": callbacks.link("call/csrcInfo/"),
                "dominantSpeakerInfo": callbacks.link("call/dominantSpeakerInfo/"),
            },
            "pstnContent": {
                "emergencyCallCountry": "",
                "platformName": "teams-cli",
                "publicApiCall": false,
            },
            "mediaContent": { "contentType": SDP_CONTENT_TYPE, "blob": sdp_offer },
        },
        "debugContent": { "ecsEtag": "\"0\"", "causeId": cause_id(message_id) },
    });
    if echo && let Some(map) = body.as_object_mut() {
        map.insert(
            "scenario".into(),
            Value::String("UserInitiatedTestCall".into()),
        );
    }
    body
}

/// Body of the `/add` POST that brings the callee into the conversation.
pub fn invite_body(caller: &Caller, callbacks: &Callbacks, callee: &Callee) -> Value {
    let mut body = json!({
        "disableUnmute": false,
        "participants": {
            "from": caller.as_participant(&callbacks.endpoint_id),
            "to": [{ "id": callee.mri(), "participantId": random_uuid() }],
        },
        "participantInvitationData": {},
        "replacementDetails": null,
        "groupContext": null,
        "groupChat": { "threadId": callee.thread_id(caller), "messageId": null },
        "links": {
            "addParticipantSuccess": callbacks.link("conversation/addParticipantSuccess/"),
            "addParticipantFailure": callbacks.link("conversation/addParticipantFailure/"),
        },
    });
    if let Callee::Person { video, .. } = callee
        && let Some(map) = body.as_object_mut()
    {
        let modalities = modalities(*video);
        map.insert(
            "participantInvitationData".into(),
            json!({ "callModalities": modalities, "callDirection": "Outgoing" }),
        );
        map.insert(
            "callInvitation".into(),
            json!({ "callModalities": modalities, "replaces": null, "transferor": null }),
        );
    }
    body
}

/// Body that tells the call controller we got its acceptance; without it
/// the call ends with 430/10065 (per ost).
pub fn acknowledgement_body(callbacks: &Callbacks) -> Value {
    json!({ "callAcceptanceAcknowledgement": callbacks.call_leg_links() })
}

/// Body that registers our callbacks on the call leg.
pub fn callback_registration_body(callbacks: &Callbacks) -> Value {
    json!({
        "callAcceptanceAcknowledgement": callbacks.call_leg_links(),
        "callParticipantUpdate": callbacks.call_leg_links(),
    })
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
    pub add_participant: Option<Url>,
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
        add_participant: link(body, "/links/addParticipant"),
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
    pub acknowledgement: Option<Url>,
    pub call_leg: Option<Url>,
    pub end: Option<Url>,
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
}

/// Links in an incoming call notification. The web client's pushes carry
/// `attach`, `mediaAnswer`, `progress` and `reject` with no offer (the
/// offer comes after attach); ost's carry `acceptance`, `end`, `mediaAnswer`
/// and the offer inline.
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
}

impl std::fmt::Debug for IncomingOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncomingOffer")
            .field("links", &self.links)
            .field("has_sdp", &self.sdp_offer.is_some())
            .field("video", &self.video)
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
    let video = invitation
        .get("callModalities")
        .and_then(Value::as_array)
        .is_some_and(|m| {
            m.iter()
                .any(|m| m.as_str().is_some_and(|m| m.eq_ignore_ascii_case("video")))
        });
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
    })
}

/// A push to one of our [`Callbacks`] paths.
#[derive(Debug, Clone)]
pub enum CallSignal {
    Accepted(Box<Acceptance>),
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
            acknowledgement: link(body, &format!("{base}/acknowledgement")),
            call_leg: link(body, &format!("{base}/callLeg")),
            end: link(body, &format!("{base}/end")),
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
#[derive(Clone, Copy)]
enum Auth {
    /// IC3 bearer token, for the conversation service.
    Bearer,
    /// Skype token, for the call links Teams hands out.
    Skype,
}

/// Calls over a signed-in [`TeamsClient`]. Requests go through their own
/// HTTP client that never follows redirects, so a token can't be carried
/// to a host this module didn't check.
pub struct TeamsCalls {
    client: Arc<TeamsClient>,
    http: reqwest::Client,
    chain_id: String,
}

impl TeamsCalls {
    pub fn new(client: Arc<TeamsClient>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HTTP_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            http,
            chain_id: random_uuid(),
        })
    }

    /// The signed-in user as a caller.
    pub fn caller(&self) -> Caller {
        let me = self.client.me();
        Caller::new(
            format!("8:orgid:{}", me.id),
            me.display_name.clone().unwrap_or_default(),
        )
    }

    async fn post(&self, url: &Url, auth: Auth, body: &Value) -> Result<reqwest::Response> {
        let message_id = random_uuid();
        let region = self.client.region().to_string();
        let send = |token: &str| {
            let request = self
                .http
                .post(url.clone())
                .header("Content-Type", "application/json")
                .header("x-microsoft-skype-chain-id", &self.chain_id)
                .header("x-microsoft-skype-message-id", &message_id)
                .header("x-microsoft-skype-client", SKYPE_CLIENT)
                .header("Referer", TEAMS_REFERER)
                .header("ms-teams-region", &region)
                .header("ms-teams-ring", TEAMS_RING)
                .json(body);
            match auth {
                Auth::Bearer => request.bearer_auth(token),
                Auth::Skype => request.header("X-Skypetoken", token),
            }
            .send()
        };
        let token = self.token(auth).await?;
        let res = send(&token).await.map_err(|e| e.without_url())?;
        if res.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(res);
        }
        self.forget(auth, &token).await;
        let token = self.token(auth).await?;
        Ok(send(&token).await.map_err(|e| e.without_url())?)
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

    async fn post_ok(&self, url: &Url, auth: Auth, body: &Value) -> Result<()> {
        let res = self.post(url, auth, body).await?;
        let _: Value = decode(res, url.path()).await?;
        Ok(())
    }

    /// Places a call: one `epconv` POST that joins with `sdp_offer`, then
    /// an `/add` for the callee. Events arrive as [`CallSignal`]s.
    pub async fn place_call(
        &self,
        caller: &Caller,
        session: &PushSession,
        callee: &Callee,
        sdp_offer: &str,
    ) -> Result<PlacedCall> {
        let gtms = self.client.region_gtms().await?;
        let epconv = epconv_url(&gtms).ok_or(CoreError::MissingField {
            url: "authz".into(),
            field: "regionGtms.calling_conversationServiceUrl",
        })?;
        let epconv = trusted(&epconv)?;
        let callbacks = Callbacks::new(session);
        let body = place_call_body(caller, &callbacks, callee, sdp_offer, &random_uuid());
        let res = self.post(&epconv, Auth::Bearer, &body).await?;
        let location = res
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let answer: Value = decode(res, epconv.path()).await?;
        let placed = parse_placed_call(&answer, location.as_deref())?;
        tracing::debug!("call placed; inviting the callee");
        let add = add_url(&placed.conversation_controller);
        self.post_ok(&add, Auth::Bearer, &invite_body(caller, &callbacks, callee))
            .await?;
        Ok(placed)
    }

    /// Confirms an [`Acceptance`] and registers our callbacks on its leg.
    pub async fn confirm(&self, session: &PushSession, acceptance: &Acceptance) -> Result<()> {
        let callbacks = Callbacks::new(session);
        if let Some(url) = &acceptance.acknowledgement {
            self.post_ok(url, Auth::Bearer, &acknowledgement_body(&callbacks))
                .await?;
        }
        if let Some(url) = &acceptance.call_leg {
            self.post_ok(url, Auth::Bearer, &callback_registration_body(&callbacks))
                .await?;
        }
        Ok(())
    }

    /// Answers an incoming call: the SDP answer first, then the acceptance
    /// (ost's order). Needs the offer inline, as in ost's notifications.
    pub async fn answer(&self, offer: &IncomingOffer, sdp_answer: &str) -> Result<()> {
        let missing = |field| CoreError::MissingField {
            url: "call notification".into(),
            field,
        };
        let media_answer = offer
            .links
            .media_answer
            .as_ref()
            .ok_or_else(|| missing("links.mediaAnswer"))?;
        self.post_ok(media_answer, Auth::Skype, &media_answer_body(sdp_answer))
            .await?;
        let acceptance = offer
            .links
            .acceptance
            .as_ref()
            .ok_or_else(|| missing("links.acceptance"))?;
        self.post_ok(acceptance, Auth::Skype, &acceptance_body(offer.video, true))
            .await
    }

    /// Hangs up through an `end` link.
    pub async fn hang_up(&self, end: &Url) -> Result<()> {
        self.post_ok(end, Auth::Skype, &json!({})).await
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
            "v=0",
            "abcdef1234",
        );
        assert_eq!(body["scenario"], "UserInitiatedTestCall");
        assert_eq!(body["conversationRequest"]["suppressDialout"], true);
        assert_eq!(
            body["groupChat"]["threadId"],
            "19:00000000-0000-0000-0000-00000000000a_cf28171e-fcfd-47e4-a1d6-79460b0b3ca0@unq.gbl.spaces"
        );
        assert_eq!(body["debugContent"]["causeId"], "abcdef12");
    }

    #[test]
    fn call_to_a_person_rings_and_carries_the_offer() {
        let body = place_call_body(&caller(), &callbacks(), &person(false), "v=0 offer", "m");
        assert!(body.get("scenario").is_none());
        assert_eq!(body["conversationRequest"]["suppressDialout"], false);
        assert_eq!(body["groupChat"]["threadId"], "19:a_b@unq.gbl.spaces");
        assert_eq!(body["callInvitation"]["mediaContent"]["blob"], "v=0 offer");
        assert_eq!(
            body["callInvitation"]["mediaContent"]["contentType"],
            SDP_CONTENT_TYPE
        );
        assert_eq!(body["participants"]["from"]["endpointId"], "endpoint-1");
        assert_eq!(body["debugContent"]["causeId"], "m");
        for name in CONVERSATION_LINKS {
            assert!(
                body["conversationRequest"]["links"][name].is_string(),
                "{name}"
            );
        }
    }

    #[test]
    fn invite_asks_for_video_only_when_wanted() {
        let audio = invite_body(&caller(), &callbacks(), &person(false));
        assert_eq!(audio["callInvitation"]["callModalities"], json!(["Audio"]));
        let video = invite_body(&caller(), &callbacks(), &person(true));
        assert_eq!(
            video["participantInvitationData"]["callModalities"],
            json!(["Audio", "Video"])
        );
        let echo = invite_body(&caller(), &callbacks(), &Callee::EchoBot);
        assert_eq!(echo["participants"]["to"][0]["id"], ECHO_BOT_MRI);
        assert!(echo.get("callInvitation").is_none());
    }

    #[test]
    fn acknowledgement_lists_every_call_leg_link() {
        let body = acknowledgement_body(&callbacks());
        let links = &body["callAcceptanceAcknowledgement"]["links"];
        for name in CALL_LEG_LINKS {
            assert!(links[name].is_string(), "{name}");
        }
        assert!(
            links["call"]
                .as_str()
                .is_some_and(|l| l.ends_with("call/updateMediaDescriptions"))
        );
        let registration = callback_registration_body(&callbacks());
        assert!(registration["callParticipantUpdate"]["links"]["end"].is_string());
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
            "links": { "addParticipant": "https://cc.skype.com/conv/1/add" }
        });
        let placed = parse_placed_call(&body, None).unwrap();
        assert_eq!(
            placed.conversation_controller.as_str(),
            "https://cc.skype.com/conv/1"
        );
        assert!(placed.add_participant.is_some());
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
        assert!(acceptance.acknowledgement.is_some());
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
}
