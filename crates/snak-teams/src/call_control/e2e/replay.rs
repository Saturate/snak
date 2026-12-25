// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Replays a [`Capture`]: the recorded ring reaches Snak through the push
//! loop's frame reader, Snak answers against the fake service, which gives
//! Teams' recorded answers, and every recorded push to the web client's
//! callback links goes to Snak's. Recorded links keep their real paths;
//! the reroute sends them to loopback, so nothing leaves the machine.
//!
//! Nobody can reach the far end of a recorded call, so each recorded offer
//! keeps its structure but carries a live far end's audio transport, keyed
//! the way the recorded offers are: SDES, or DTLS only. What the offer
//! looked like as sent is reported separately.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::Url;
use serde_json::Value;
use snak_calls::dtls::{DtlsIdentity, Fingerprint};
use snak_calls::sdp;
use snak_chat::Event;

use super::capture::{
    CAPTURE_ENV, Capture, Kind, differences, fixture_dir, push_payload, sdp_differences, sdp_shape,
};
use super::fake_teams::{FakeTeams, Request, Service};
use super::far_end::{FarCall, FarEnd, Keys};
use super::{Setup, Snak, WAIT, our_participant_ids, snak};
use crate::trouter::call_body_for_tests;

/// How long an offer may go unanswered before it counts as unanswered.
const ANSWER_WAIT: Duration = Duration::from_secs(3);
const TRANSPORT: [&str; 6] = [
    "a=ice-ufrag:",
    "a=ice-pwd:",
    "a=candidate:",
    "a=crypto:",
    "a=fingerprint:",
    "a=setup:",
];

/// What happened when Snak lived through a capture.
pub(crate) struct Outcome {
    /// Snak's call-control requests, in order.
    pub(crate) order: Vec<Kind>,
    pub(crate) requests: Vec<Request>,
    /// The recorded offers as sent: each parses, has an SDES key, and a
    /// DTLS fingerprint.
    pub(crate) offers: Vec<OfferFacts>,
    /// Snak's answer to each offer it answered, with the offer it answered.
    pub(crate) answers: Vec<(String, String)>,
    pub(crate) unanswered: usize,
    pub(crate) connected: bool,
    pub(crate) ended: bool,
    /// Requests that spoke as a participant other than the one the ring
    /// named; empty when the ring named none.
    pub(crate) other_participants: usize,
    /// Requests that spoke as the participant the ring named.
    pub(crate) named_requests: usize,
    /// The ring named the participant this user answers as.
    pub(crate) participant_named: bool,
}

pub(crate) struct OfferFacts {
    pub(crate) parses: bool,
    pub(crate) sdes: bool,
    pub(crate) dtls: bool,
}

/// `offer` with its first audio m-line on `live`'s audio transport: port,
/// ICE credentials, candidates and keys (SDES, or DTLS fingerprint and
/// setup).
pub(crate) fn splice_transport(offer: &str, live: &str) -> String {
    let mut live_port = None;
    let mut live_transport = Vec::new();
    let mut in_audio = false;
    for line in live.lines().map(str::trim) {
        if let Some(m) = line.strip_prefix("m=") {
            in_audio = m.starts_with("audio ");
            if in_audio {
                live_port = m.split_whitespace().nth(1).map(str::to_string);
            }
        } else if in_audio && TRANSPORT.iter().any(|t| line.starts_with(t)) {
            live_transport.push(line.to_string());
        }
    }
    let mut out = Vec::new();
    let (mut in_audio, mut spliced) = (false, false);
    for line in offer.lines().map(str::trim_end) {
        if let Some(m) = line.strip_prefix("m=") {
            in_audio = !spliced && m.starts_with("audio ");
            if in_audio {
                spliced = true;
                let mut parts: Vec<&str> = m.split_whitespace().collect();
                if let (Some(port), Some(live)) = (parts.get_mut(1), live_port.as_deref()) {
                    *port = live;
                }
                out.push(format!("m={}", parts.join(" ")));
                out.extend(live_transport.iter().cloned());
                continue;
            }
        }
        if in_audio && TRANSPORT.iter().any(|t| line.starts_with(t)) {
            continue;
        }
        if line.starts_with("c=") {
            out.push("c=IN IP4 127.0.0.1".into());
            continue;
        }
        out.push(line.to_string());
    }
    let mut sdp = out.join("\r\n");
    sdp.push_str("\r\n");
    sdp
}

fn text_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

/// Our `conversationEnd` callback, from the attach body's `join` action.
fn joined_conversation_end(attach: &Value) -> Option<&str> {
    attach
        .get("additionalActions")?
        .as_array()?
        .iter()
        .find(|action| action.get("name").and_then(Value::as_str) == Some("join"))
        .and_then(|join| text_at(join, "/input/conversationRequest/links/conversationEnd"))
}

fn path_of(link: &str) -> Option<String> {
    Url::parse(link).ok().map(|url| url.path().to_string())
}

fn first_of(teams: &FakeTeams, kind: Kind) -> Option<Request> {
    teams
        .requests()
        .into_iter()
        .find(|r| Kind::of_request(r) == kind)
}

/// Waits for Snak's first request of `kind`; panics naming only the kind.
async fn wait_kind(teams: &FakeTeams, kind: Kind) -> Request {
    let started = Instant::now();
    loop {
        if let Some(request) = first_of(teams, kind) {
            return request;
        }
        assert!(started.elapsed() < WAIT, "Snak sent no {kind:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_path(teams: &FakeTeams, path: &str, within: Duration) -> Option<Request> {
    let started = Instant::now();
    while started.elapsed() < within {
        if let Some(request) = teams.find(path) {
            return Some(request);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    None
}

/// Takes Snak's events until the call ends or `WAIT` passes.
async fn ends(snak: &mut Snak) -> bool {
    let started = Instant::now();
    while started.elapsed() < WAIT {
        match tokio::time::timeout(WAIT, snak.events.recv()).await {
            Ok(Some(Event::CallEnded(_))) => return true,
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return false,
        }
    }
    false
}

async fn connects(snak: &mut Snak) -> bool {
    matches!(
        tokio::time::timeout(WAIT, snak.events.recv()).await,
        Ok(Some(Event::CallConnected { .. }))
    )
}

fn offer_facts(offer: &str) -> OfferFacts {
    let parsed = sdp::parse_sdp_offer(offer).ok();
    OfferFacts {
        parses: parsed.is_some(),
        sdes: parsed
            .as_ref()
            .is_some_and(|info| sdp::select_crypto(&info.crypto_lines).is_some()),
        dtls: parsed.is_some_and(|info| {
            info.fingerprint
                .as_deref()
                .is_some_and(|f| Fingerprint::parse(f).is_ok())
        }),
    }
}

fn recorded_offers(capture: &Capture) -> impl Iterator<Item = &str> {
    capture
        .callbacks
        .iter()
        .filter_map(|c| text_at(&c.body, "/mediaNegotiation/mediaContent/blob"))
}

/// SDES when every recorded offer carries a key, else DTLS only, as Teams'
/// offers to the web client are.
fn keys_like(capture: &Capture) -> Keys {
    if recorded_offers(capture).all(|offer| offer_facts(offer).sdes) {
        Keys::Sdes
    } else {
        Keys::DtlsOnly
    }
}

/// Lives through `capture` as Snak.
pub(crate) async fn replay(capture: &Capture) -> Outcome {
    let teams = FakeTeams::start_with(Service {
        script: Arc::new(Mutex::new(capture.script())),
        ..Service::default()
    });
    let mut snak = snak(
        &teams,
        Setup {
            video: capture.accepts_video(),
            ..Setup::default()
        },
    );
    let ring = capture.ring().expect("the capture has a ring");
    let call_id = text_at(ring, "/callId")
        .expect("the ring names its call")
        .to_string();
    let named = push_payload(ring).and_then(|p| {
        text_at(&p, "/callNotification/to/participantId")
            .or_else(|| text_at(&p, "/debugContent/participantId"))
            .map(str::to_string)
    });
    snak.deliver(call_body_for_tests(&snak.session, ring)).await;
    wait_kind(&teams, Kind::Progress).await;
    if snak.answer(&call_id).await.is_err() {
        panic!("Snak didn't answer the ring");
    }
    let attach = wait_kind(&teams, Kind::Attach).await;
    let accept = wait_kind(&teams, Kind::Accept).await;
    for push in capture.answered_elsewhere() {
        snak.deliver(call_body_for_tests(&snak.session, push)).await;
    }

    let mut far = FarEnd::keyed(false, keys_like(capture)).await;
    let live = far.offer();
    let mut far_call: Option<FarCall> = None;
    let mut connected = false;
    let mut ended = false;
    let mut offers = Vec::new();
    let mut answers = Vec::new();
    let mut unanswered = 0;
    let mut acknowledge: Option<String> = None;
    for callback in &capture.callbacks {
        let link = match callback.name.as_str() {
            "call/mediaRenegotiation" => {
                text_at(&accept.body, "/callAcceptance/links/mediaRenegotiation")
            }
            "call/mediaAcknowledgement" => acknowledge.as_deref(),
            "call/end" => text_at(&attach.body, "/attach/links/end"),
            "conversation/conversationEnd" => joined_conversation_end(&attach.body),
            _ => None,
        };
        let Some(link) = link.map(str::to_string) else {
            continue;
        };
        if callback.name != "call/mediaRenegotiation" {
            snak.signal(&link, callback.body.clone()).await;
            if callback.name == "call/end" {
                ended = ends(&mut snak).await;
            }
            continue;
        }
        let Some(offer) = text_at(&callback.body, "/mediaNegotiation/mediaContent/blob") else {
            continue;
        };
        offers.push(offer_facts(offer));
        let spliced = splice_transport(offer, &live);
        let mut body = callback.body.clone();
        if let Some(blob) = body.pointer_mut("/mediaNegotiation/mediaContent/blob") {
            *blob = Value::String(spliced.clone());
        }
        let Some(answer_at) =
            text_at(&body, "/mediaNegotiation/links/mediaAnswer").and_then(path_of)
        else {
            continue;
        };
        snak.signal(&link, body).await;
        let Some(answered) = wait_path(&teams, &answer_at, ANSWER_WAIT).await else {
            unanswered += 1;
            continue;
        };
        let Some(answer) = text_at(&answered.body, "/mediaAnswer/mediaContent/blob") else {
            unanswered += 1;
            continue;
        };
        acknowledge =
            text_at(&answered.body, "/mediaAnswer/links/mediaAcknowledgement").map(str::to_string);
        if far_call.is_none() {
            far_call = Some(far.connect(answer, true).await);
            connected = connects(&mut snak).await;
        }
        answers.push((spliced, answer.to_string()));
    }
    for push in capture.ended() {
        snak.deliver(call_body_for_tests(&snak.session, push)).await;
    }
    if let Some(far_call) = far_call {
        far_call.media.stop().await;
    }
    teams.assert_tokens_stayed_put_naming(|request| format!("{:?}", Kind::of_request(request)));
    let requests = teams.requests();
    let speaking = |as_named: bool| {
        named.as_deref().map_or(0, |named| {
            requests
                .iter()
                .filter(|r| {
                    our_participant_ids(&r.body)
                        .iter()
                        .any(|id| (id == named) == as_named)
                })
                .count()
        })
    };
    let (named_requests, other_participants) = (speaking(true), speaking(false));
    Outcome {
        order: requests
            .iter()
            .map(Kind::of_request)
            .filter(|k| *k != Kind::RelayToken)
            .collect(),
        requests,
        offers,
        answers,
        unanswered,
        connected,
        ended,
        other_participants,
        named_requests,
        participant_named: named.is_some(),
    }
}

/// Shape differences between Snak's requests and the web client's, step
/// by step, then between the order the steps went in.
pub(crate) fn report(capture: &Capture, outcome: &Outcome) -> Vec<String> {
    let mut found = Vec::new();
    for kind in Kind::COMPARED {
        let real = capture.first(kind);
        let ours = outcome
            .requests
            .iter()
            .find(|r| Kind::of_request(r) == kind);
        match (real, ours) {
            (Some(real), Some(ours)) => {
                found.extend(differences(&format!("{kind:?}"), real, ours));
            }
            (Some(_), None) => found.push(format!("{kind:?}: Snak never sends this step")),
            (None, Some(_)) => found.push(format!("{kind:?}: the capture has no such step")),
            (None, None) => {}
        }
    }
    let theirs = collapse(&capture.order());
    let mine = collapse(&outcome.order);
    if theirs != mine {
        found.push(format!("order: web client {theirs:?}"));
        found.push(format!("order: Snak       {mine:?}"));
    }
    found
}

/// Answers Snak gave, against the web client's answer to the same offer.
pub(crate) fn answer_report(capture: &Capture, outcome: &Outcome) -> Vec<String> {
    let real: Vec<&str> = capture
        .steps
        .iter()
        .filter(|s| s.kind == Kind::Answer)
        .filter_map(|s| text_at(&s.request, "/mediaAnswer/mediaContent/blob"))
        .collect();
    outcome
        .answers
        .iter()
        .zip(real)
        .enumerate()
        .flat_map(|(index, ((_, ours), real))| {
            sdp_differences(&format!("Answer {index} sdp"), real, ours)
        })
        .collect()
}

/// Runs of one kind as one entry, with how many there were.
pub(crate) fn collapse(order: &[Kind]) -> Vec<(Kind, usize)> {
    let mut runs: Vec<(Kind, usize)> = Vec::new();
    for kind in order {
        match runs.last_mut() {
            Some((last, count)) if last == kind => *count += 1,
            _ => runs.push((*kind, 1)),
        }
    }
    runs
}

/// The differences [`KNOWN_DIFFERENCES`] pins: all but SDP attributes.
fn known(found: &[String]) -> Vec<String> {
    found
        .iter()
        .filter(|line| !line.contains(" sdp: section ") || line.contains(" is "))
        .cloned()
        .collect()
}

fn fixture() -> Capture {
    Capture::load(&fixture_dir()).expect("the committed capture loads")
}

fn medias(sdp: &str) -> Vec<String> {
    sdp_shape(sdp)
        .into_iter()
        .skip(1)
        .map(|s| s.media.split(' ').next().unwrap_or_default().to_string())
        .collect()
}

/// Where Snak's requests differ in shape from the web client's in the
/// committed capture, down to SDP m-lines; attribute names are left to the
/// real capture's report. A change here is a change in what Snak sends.
const KNOWN_DIFFERENCES: &[&str] = &[
    "Progress: missing header ms-teams-partition",
    "Progress: missing header x-ms-migration",
    "Attach: missing header ms-teams-partition",
    "Attach: missing header x-ms-migration",
    "EndpointState: missing header ms-teams-partition",
    "EndpointState: missing header x-ms-migration",
    "Accept: missing header ms-teams-partition",
    "Accept: missing header x-ms-migration",
    "Accept: missing key callAcceptance.mediaContent.applyChannelParameters",
    "Accept: missing key callAcceptance.mediaContent.applyChannelParameters.multiChannelParameter",
    "Accept: missing key callAcceptance.mediaContent.applyChannelParameters.multiChannelParameter.mediaParameter",
    "Accept: missing key callAcceptance.mediaContent.applyChannelParameters.multiChannelParameter.mids",
    "Accept: missing key callAcceptance.mediaContent.clientLocation",
    "Accept: missing key callAcceptance.mediaContent.mediaLegId",
    "Accept sdp: section 2 is video RTP/SAVP where Snak has -",
    "EndpointMetadata: Snak never sends this step",
    "ParticipantProperties: Snak never sends this step",
    "Answer: missing header ms-teams-partition",
    "Answer: missing header x-ms-migration",
    "Answer: missing key debugContent",
    "Answer: missing key debugContent.callId",
    "Answer: missing key debugContent.endpointId",
    "Answer: missing key mediaAnswer.mediaContent.applyChannelParameters",
    "Answer: missing key mediaAnswer.mediaContent.applyChannelParameters.multiChannelParameter",
    "Answer: missing key mediaAnswer.mediaContent.applyChannelParameters.multiChannelParameter.mediaParameter",
    "Answer: missing key mediaAnswer.mediaContent.applyChannelParameters.multiChannelParameter.mids",
    "Answer: missing key mediaAnswer.mediaContent.clientLocation",
    "Answer: missing key mediaAnswer.mediaContent.mediaLegId",
    "Answer sdp: section 2 (video RTP/SAVP) is live where Snak's is refused",
    "Answer sdp: section 3 (x-data RTP/SAVP) is live where Snak's is refused",
    "order: web client [(Attach, 1), (Progress, 1), (EndpointState, 1), (Accept, 1), (EndpointMetadata, 1), (ParticipantProperties, 1), (Answer, 10)]",
    "order: Snak       [(Progress, 1), (Attach, 1), (EndpointState, 1), (Accept, 1), (Answer, 10)]",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_recorded_call_is_answered_step_for_step_and_every_offer_gets_an_answer() {
    let capture = fixture();
    let outcome = replay(&capture).await;
    let offers = outcome.offers.len();
    assert!(offers > 1, "the capture renegotiates");
    assert_eq!(
        collapse(&outcome.order),
        [
            (Kind::Progress, 1),
            (Kind::Attach, 1),
            (Kind::EndpointState, 1),
            (Kind::Accept, 1),
            (Kind::Answer, offers),
        ]
    );
    assert_eq!(outcome.unanswered, 0);
    assert!(outcome.connected, "media connected on the first offer");
    assert!(outcome.ended, "the caller's hang-up ended the call");
    for (offer, answer) in &outcome.answers {
        assert!(
            sdp::parse_sdp_offer(answer).is_ok(),
            "an answer doesn't parse"
        );
        assert_eq!(medias(answer), medias(offer), "an answer skips an m-line");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_request_speaks_as_the_participant_the_ring_named() {
    let outcome = replay(&fixture()).await;
    assert!(outcome.participant_named);
    assert!(outcome.named_requests > 0, "no request named a participant");
    assert_eq!(outcome.other_participants, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snak_differs_from_the_web_client_only_where_it_is_known_to() {
    let capture = fixture();
    let outcome = replay(&capture).await;
    let found = known(&report(&capture, &outcome));
    assert_eq!(found, KNOWN_DIFFERENCES, "{}", found.join("\n"));
}

#[test]
fn every_recorded_offer_parses_and_the_committed_ones_carry_an_sdes_key() {
    let capture = fixture();
    let offers: Vec<OfferFacts> = recorded_offers(&capture).map(offer_facts).collect();
    assert!(!offers.is_empty());
    assert!(offers.iter().all(|o| o.parses && o.sdes));
}

/// `offer` keyed as Teams keys its offers to the web client: no SDES key,
/// and `fingerprint` with `a=setup:passive` on every m-line.
fn as_dtls_only(offer: &str, fingerprint: &Fingerprint) -> String {
    let mut out = String::new();
    for line in offer.lines().map(str::trim_end) {
        if line.starts_with("a=crypto:") {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
        if line.starts_with("m=") {
            out.push_str(&format!("a=fingerprint:{}\r\n", fingerprint.sdp_value()));
            out.push_str("a=setup:passive\r\n");
        }
    }
    out
}

/// The committed capture with its offers keyed DTLS only, under the
/// fingerprint of a certificate made for the test.
fn dtls_only_fixture() -> Capture {
    let mut capture = fixture();
    let placeholder = DtlsIdentity::generate().expect("a DTLS certificate");
    for callback in &mut capture.callbacks {
        if let Some(blob) = callback
            .body
            .pointer_mut("/mediaNegotiation/mediaContent/blob")
            && let Some(offer) = blob.as_str()
        {
            *blob = Value::String(as_dtls_only(offer, placeholder.fingerprint()));
        }
    }
    capture
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_recorded_call_with_dtls_only_offers_connects_and_answers_every_offer_with_dtls() {
    let capture = dtls_only_fixture();
    assert_eq!(keys_like(&capture), Keys::DtlsOnly);
    let outcome = replay(&capture).await;
    assert!(outcome.offers.len() > 1, "the capture renegotiates");
    assert!(outcome.offers.iter().all(|o| o.parses && o.dtls && !o.sdes));
    assert_eq!(outcome.unanswered, 0);
    assert!(outcome.connected, "media connected over DTLS-SRTP");
    assert!(outcome.ended, "the caller's hang-up ended the call");
    for (offer, answer) in &outcome.answers {
        let audio = answer.split("m=video").next().unwrap_or_default();
        assert!(audio.contains("a=fingerprint:sha-256 ") && audio.contains("a=setup:active"));
        assert!(!audio.contains("a=crypto:"));
        assert_eq!(medias(answer), medias(offer), "an answer skips an m-line");
    }
}

#[test]
fn a_spliced_offer_keeps_its_m_lines_and_takes_the_live_audio_transport() {
    let offer = "v=0\r\nc=IN IP4 192.0.2.1\r\nm=audio 5000 RTP/SAVP 0\r\na=ice-ufrag:old\r\n\
        a=fingerprint:sha-256 0A\r\na=setup:passive\r\n\
        a=candidate:1 1 UDP 1 192.0.2.1 5000 typ host\r\nm=video 0 RTP/SAVP 107\r\na=ice-ufrag:v\r\n";
    let live = "v=0\r\nm=audio 4000 RTP/SAVP 0\r\na=ice-ufrag:new\r\n\
        a=candidate:1 1 UDP 1 127.0.0.1 4000 typ host\r\na=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:k\r\n";
    let spliced = splice_transport(offer, live);
    assert_eq!(medias(&spliced), ["audio", "video"]);
    assert!(spliced.contains("m=audio 4000 RTP/SAVP 0"));
    assert!(spliced.contains("a=ice-ufrag:new") && !spliced.contains("a=ice-ufrag:old"));
    assert!(
        spliced.contains("a=ice-ufrag:v"),
        "video keeps its own transport"
    );
    assert!(spliced.contains("a=crypto:1") && !spliced.contains("192.0.2.1"));
    assert!(
        !spliced.contains("a=fingerprint:") && !spliced.contains("a=setup:"),
        "the recorded keys go with the recorded transport"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "replays a real capture named by SNAK_CALL_CAPTURE"]
async fn a_real_capture_replays_and_lists_where_snak_differs() {
    let Some(dir) = std::env::var_os(CAPTURE_ENV) else {
        println!("skipped: {CAPTURE_ENV} unset");
        return;
    };
    let capture = Capture::load(std::path::Path::new(&dir)).unwrap_or_else(|e| panic!("{e}"));
    let outcome = replay(&capture).await;
    let count = |f: fn(&OfferFacts) -> bool| outcome.offers.iter().filter(|o| f(o)).count();
    println!("web client steps: {:?}", collapse(&capture.order()));
    println!("Snak steps:       {:?}", collapse(&outcome.order));
    println!(
        "pushes: ring {}, answered elsewhere {}, ended {}",
        usize::from(capture.ring().is_some()),
        capture.answered_elsewhere().len(),
        capture.ended().len()
    );
    println!(
        "offers: {}, parse {}, carry an SDES key {}, carry a DTLS fingerprint {}; far end keyed {:?}",
        outcome.offers.len(),
        count(|o| o.parses),
        count(|o| o.sdes),
        count(|o| o.dtls),
        keys_like(&capture)
    );
    let ending = if capture.callbacks.iter().any(|c| c.name == "call/end") {
        format!("ended by the far end {}", outcome.ended)
    } else {
        "capture has no call/end".to_string()
    };
    println!(
        "answered {} of {} (on a live audio transport); connected {}; {ending}",
        outcome.answers.len(),
        outcome.offers.len(),
        outcome.connected
    );
    println!(
        "participant named by the ring {}; requests speaking as it {}, as another {}",
        outcome.participant_named, outcome.named_requests, outcome.other_participants
    );
    let found = report(&capture, &outcome);
    for line in &found {
        println!("{line}");
    }
    println!(
        "the committed capture's known differences still hold: {}",
        known(&found) == KNOWN_DIFFERENCES
    );
    for line in answer_report(&capture, &outcome) {
        println!("{line}");
    }
    assert_eq!(
        count(|o| o.parses),
        outcome.offers.len(),
        "an offer doesn't parse"
    );
    assert_eq!(outcome.unanswered, 0, "an offer went unanswered");
    assert!(outcome.connected, "media never connected");
    if capture.callbacks.iter().any(|c| c.name == "call/end") {
        assert!(outcome.ended, "the far end's hang-up didn't end the call");
    }
    assert_eq!(outcome.other_participants, 0);
}
