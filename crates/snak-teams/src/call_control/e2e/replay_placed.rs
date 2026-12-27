// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Replays a [`Capture`] of a call the web client placed: Snak places the
//! same call against the fake service, which gives Teams' recorded
//! answers, and every recorded push to the web client's callback links goes
//! to Snak, at the link as Trouter relayed it (often without a scheme)
//! and with the headers it came with. Teams' acceptance carries a live far end's answer to Snak's
//! own offer, keyed the way the recorded answer is (SDES, or DTLS in the
//! recorded role), since the recorded answer answers the web client's
//! offer. Snak hangs up where the web client did, before the recorded
//! `call/end`, and its requests and its reply to the acceptance are
//! compared with the web client's.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use snak_calls::dtls::{DtlsRole, Setup as DtlsSetup};
use snak_calls::sdp;
use snak_chat::Event;

use super::capture::{Capture, Kind, PLACED_CAPTURE_ENV, key_paths, placed_fixture_dir};
use super::fake_teams::{FakeTeams, Request, Service};
use super::far_end::{FarCall, FarEnd, Keys};
use super::replay::{collapse, known, medias, report_steps, text_at, wait_kind};
use super::{CONNECT_WAIT, HEARD_FRAMES, SURL, Setup, Snak, WAIT, person, snak};
use crate::calls::{Callee, ECHO_BOT_MRI};

const ACKNOWLEDGEMENT: &str = "AcceptanceAcknowledgement";
const OFFER: &str = "/callInvitation/mediaContent/blob";

/// What happened when Snak placed a capture's call.
pub(crate) struct Outcome {
    pub(crate) order: Vec<Kind>,
    pub(crate) requests: Vec<Request>,
    /// Snak's whole reply to Teams' acceptance, its body parsed.
    pub(crate) reply: Value,
    /// The capture's call went to the sound test bot.
    pub(crate) echo: bool,
    pub(crate) answer: AnswerFacts,
    pub(crate) connected: bool,
    pub(crate) heard: bool,
    pub(crate) ended: bool,
    /// Snak's offer and the far end's answer to it.
    pub(crate) offer: String,
    pub(crate) live_answer: String,
}

/// How Teams' recorded answer keys audio.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AnswerFacts {
    pub(crate) parses: bool,
    pub(crate) sdes: bool,
    pub(crate) dtls: bool,
    /// Its `a=setup` on audio.
    pub(crate) setup: Option<DtlsSetup>,
}

fn acceptance(capture: &Capture) -> Option<&Value> {
    capture
        .callbacks
        .iter()
        .find(|c| c.name == "call/acceptance")
        .map(|c| &c.body)
}

pub(crate) fn answer_facts(capture: &Capture) -> AnswerFacts {
    let Some(answer) =
        acceptance(capture).and_then(|a| text_at(a, "/callAcceptance/mediaContent/blob"))
    else {
        return AnswerFacts::default();
    };
    let keys = sdp::offered_keys(answer, "audio", None, sdp::Exchange::Answer);
    AnswerFacts {
        parses: sdp::parse_sdp_offer(answer).is_ok(),
        sdes: keys.as_ref().is_some_and(|k| k.crypto.is_some()),
        dtls: keys.as_ref().is_some_and(|k| k.fingerprint.is_some()),
        setup: keys.and_then(|k| k.setup),
    }
}

/// The far end, keyed as the recorded answer: SDES when it carries a key,
/// else DTLS in the role its `a=setup` takes.
async fn far_end_like(facts: AnswerFacts) -> FarEnd {
    if facts.sdes || !facts.dtls {
        return FarEnd::keyed(false, Keys::Sdes).await;
    }
    let far = FarEnd::keyed(false, Keys::DtlsOnly).await;
    match facts.setup {
        Some(DtlsSetup::Active) => far.answering_as(DtlsRole::Client),
        _ => far.answering_as(DtlsRole::Server),
    }
}

/// The recorded call went to the sound test bot: its `/add` names it.
fn to_echo_bot(capture: &Capture) -> bool {
    capture.first(Kind::Add).is_some_and(|add| {
        add.request
            .pointer("/participants/to")
            .and_then(Value::as_array)
            .is_some_and(|to| {
                to.iter()
                    .any(|t| t.get("id").and_then(Value::as_str) == Some(ECHO_BOT_MRI))
            })
    })
}

/// Waits for Snak's first request of `kind`; panics naming only the kind
/// and how long it waited.
async fn wait_kind_within(teams: &FakeTeams, kind: Kind, within: Duration) {
    let started = Instant::now();
    while !teams.requests().iter().any(|r| Kind::of_request(r) == kind) {
        assert!(
            started.elapsed() < within,
            "Snak sent no {kind:?} within {within:?}, as the web client did"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn connects(snak: &mut Snak) -> bool {
    matches!(
        tokio::time::timeout(CONNECT_WAIT, snak.events.recv()).await,
        Ok(Some(Event::CallConnected { .. }))
    )
}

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

/// Whether each side heard the other within [`CONNECT_WAIT`].
async fn hear(snak: &Snak, far: &FarCall) -> bool {
    let check =
        || far.heard.loud_since(0) >= HEARD_FRAMES && snak.heard.loud_since(0) >= HEARD_FRAMES;
    let started = Instant::now();
    while started.elapsed() < CONNECT_WAIT {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// Places `capture`'s call as Snak and hangs up where the web client did.
pub(crate) async fn replay(capture: &Capture) -> Outcome {
    let teams = FakeTeams::start_with(Service {
        script: Arc::new(Mutex::new(capture.script())),
        ..Service::default()
    });
    let mut snak = snak(&teams, Setup::default());
    let echo = to_echo_bot(capture);
    let callee = if echo { Callee::EchoBot } else { person(false) };
    let id = snak
        .control
        .place(
            &snak.client,
            Some(snak.session.clone()),
            callee,
            "Far end".into(),
        )
        .await
        .unwrap_or_else(|_| panic!("Snak didn't place the call"));
    let epconv = wait_kind(&teams, Kind::Place).await;
    let offer = epconv.sdp(OFFER);
    let facts = answer_facts(capture);
    let mut far = far_end_like(facts).await;
    let live_answer = far.answer(&offer);

    let mut reply = Value::Null;
    let mut far_call = None;
    let mut connected = false;
    let mut heard = false;
    let ending = capture
        .callbacks
        .iter()
        .position(|c| c.name == "call/end")
        .unwrap_or(capture.callbacks.len());
    let (before, after) = capture.callbacks.split_at(ending);
    for callback in before {
        if callback.name != "call/acceptance" {
            snak.push(&callback.url, &callback.headers, callback.body.clone())
                .await;
            continue;
        }
        let mut body = callback.body.clone();
        if let Some(blob) = body.pointer_mut("/callAcceptance/mediaContent/blob") {
            *blob = Value::String(live_answer.clone());
        }
        reply = snak.push(&callback.url, &callback.headers, body).await;
        let call = far.connect(&offer, false).await;
        connected = connects(&mut snak).await;
        if connected {
            heard = hear(&snak, &call).await;
        }
        far_call = Some(call);
    }
    for kind in [Kind::Add, Kind::EndpointMetadata] {
        if capture.first(kind).is_some() {
            wait_kind_within(&teams, kind, WAIT).await;
        }
    }
    let hung_up = snak.control.hang_up(&snak.client, &id).await.is_ok();
    let ended = hung_up && ends(&mut snak).await;
    if capture.first(Kind::Leave).is_some() {
        wait_kind_within(&teams, Kind::Leave, WAIT).await;
    }
    for callback in after {
        snak.push(&callback.url, &callback.headers, callback.body.clone())
            .await;
    }
    if let Some(far_call) = far_call {
        far_call.media.stop().await;
    }
    teams.assert_tokens_stayed_put_naming(|request| format!("{:?}", Kind::of_request(request)));
    let requests = teams.requests();
    Outcome {
        order: requests
            .iter()
            .map(Kind::of_request)
            .filter(|k| *k != Kind::RelayToken)
            .collect(),
        requests,
        reply,
        echo,
        answer: facts,
        connected,
        heard,
        ended,
        offer,
        live_answer,
    }
}

/// Every link in Snak's acknowledgement is under its own push session,
/// whatever form the recorded push's URL took.
pub(crate) fn acknowledged_with_session_links(outcome: &Outcome) -> bool {
    outcome.reply["body"]["callAcceptanceAcknowledgement"]["links"]
        .as_object()
        .is_some_and(|links| {
            !links.is_empty()
                && links
                    .values()
                    .all(|l| l.as_str().is_some_and(|l| l.starts_with(SURL)))
        })
}

/// [`report_steps`], then where Snak's reply to the acceptance differs in
/// shape from the web client's.
pub(crate) fn report(capture: &Capture, outcome: &Outcome) -> Vec<String> {
    let mut found = report_steps(capture, &outcome.requests, &outcome.order);
    let real = capture
        .callbacks
        .iter()
        .find(|c| c.name == "call/acceptance")
        .and_then(|c| c.reply.as_ref());
    let body = &outcome.reply["body"];
    match real {
        Some(real) => {
            let mine: BTreeSet<String> = outcome
                .reply
                .get("headers")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .map(|(name, _)| name.to_ascii_lowercase())
                .collect();
            found.extend(
                real.headers
                    .difference(&mine)
                    .map(|h| format!("{ACKNOWLEDGEMENT}: missing header {h}")),
            );
            found.extend(
                mine.difference(&real.headers)
                    .map(|h| format!("{ACKNOWLEDGEMENT}: extra header {h}")),
            );
            let (theirs, mine) = (key_paths(&real.body), key_paths(body));
            found.extend(
                theirs
                    .difference(&mine)
                    .map(|k| format!("{ACKNOWLEDGEMENT}: missing key {k}")),
            );
            found.extend(
                mine.difference(&theirs)
                    .map(|k| format!("{ACKNOWLEDGEMENT}: extra key {k}")),
            );
        }
        None if !body.is_null() => {
            found.push(format!(
                "{ACKNOWLEDGEMENT}: the web client replied without one"
            ));
        }
        None => {}
    }
    found
}

fn fixture() -> Capture {
    Capture::load(&placed_fixture_dir()).expect("the committed placed capture loads")
}

/// Where Snak's requests differ in shape from the web client's in the
/// committed placed capture, down to SDP m-lines. A change here is a
/// change in what Snak sends. The sound test offers audio only, so the
/// web client's extra video and data m-lines have no counterpart, nothing
/// to describe in `mediaDescriptions`, and no video send limits to apply
/// through `ChannelParameters`. `participantPropertyBag.aiVoiceConsent` is
/// a consent the user gives in the web client; Snak doesn't give it for
/// them. The web client's reply names its own Trouter client, which the
/// push doesn't carry and Snak has no counterpart for.
const KNOWN_DIFFERENCES: &[&str] = &[
    "Place: missing key callInvitation.mediaContent.mediaDescriptions.descriptions[].direction",
    "Place: missing key callInvitation.mediaContent.mediaDescriptions.descriptions[].label",
    "Place: missing key callInvitation.mediaContent.mediaDescriptions.descriptions[].mid",
    "Place: missing key participantPropertyBag",
    "Place: missing key participantPropertyBag.aiVoiceConsent",
    "Place: missing key participantPropertyBag.aiVoiceConsent.sequenceNumber",
    "Place: missing key participantPropertyBag.aiVoiceConsent.value",
    "Place: missing key participantPropertyBag.aiVoiceConsent.value.aiVoiceConsentValue",
    "Place sdp: section 2 is video RTP/SAVP where Snak has -",
    "Place sdp: section 3 is video RTP/SAVP where Snak has -",
    "Place sdp: section 4 is video RTP/SAVP where Snak has -",
    "Place sdp: section 5 is video RTP/SAVP where Snak has -",
    "Place sdp: section 6 is video RTP/SAVP where Snak has -",
    "Place sdp: section 7 is video RTP/SAVP where Snak has -",
    "Place sdp: section 8 is video RTP/SAVP where Snak has -",
    "Place sdp: section 9 is video RTP/SAVP where Snak has -",
    "Place sdp: section 10 is video RTP/SAVP where Snak has -",
    "Place sdp: section 11 is video RTP/SAVP where Snak has -",
    "Place sdp: section 12 is video RTP/SAVP where Snak has -",
    "Place sdp: section 13 is x-data RTP/SAVP where Snak has -",
    "ChannelParameters: Snak never sends this step",
    "order: web client [(Place, 1), (Add, 1), (EndpointMetadata, 1), (ChannelParameters, 1), (Leave, 1)]",
    "order: Snak       [(Place, 1), (Add, 1), (EndpointMetadata, 1), (Leave, 1)]",
    "AcceptanceAcknowledgement: missing header trouter-client",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_recorded_sound_test_is_placed_step_for_step_connects_and_is_left() {
    let capture = fixture();
    let outcome = replay(&capture).await;
    assert!(
        outcome.echo,
        "the committed capture calls the sound test bot"
    );
    assert!(outcome.answer.parses && outcome.answer.dtls && !outcome.answer.sdes);
    assert_eq!(
        outcome.answer.setup,
        Some(DtlsSetup::Passive),
        "Teams answers a placed call as the DTLS server"
    );
    assert!(outcome.connected, "media connected on Teams' acceptance");
    assert!(outcome.heard, "each side heard the other");
    assert!(outcome.ended, "hanging up ended the call");
    assert_eq!(
        collapse(&outcome.order),
        [
            (Kind::Place, 1),
            (Kind::Add, 1),
            (Kind::EndpointMetadata, 1),
            (Kind::Leave, 1),
        ]
    );
    assert!(
        capture
            .callbacks
            .iter()
            .any(|c| c.name == "call/acceptance" && c.url.starts_with("//")),
        "the committed acceptance came to a link without a scheme"
    );
    assert!(
        acknowledged_with_session_links(&outcome),
        "the acceptance is acknowledged with the session's links"
    );
    assert_eq!(medias(&outcome.live_answer), medias(&outcome.offer));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_placed_call_is_left_as_the_participant_that_placed_it() {
    let outcome = replay(&fixture()).await;
    let ours = |kind: Kind| {
        outcome
            .requests
            .iter()
            .find(|r| Kind::of_request(r) == kind)
            .and_then(|r| text_at(&r.body, "/participants/from/participantId"))
            .map(str::to_string)
    };
    let placed = ours(Kind::Place);
    assert!(placed.is_some());
    for kind in [Kind::Add, Kind::EndpointMetadata, Kind::Leave] {
        assert_eq!(ours(kind), placed, "{kind:?}");
    }
    let leave = outcome
        .requests
        .iter()
        .find(|r| Kind::of_request(r) == Kind::Leave)
        .expect("left");
    assert_eq!(leave.body["callTransactionEnd"]["code"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snak_places_calls_like_the_web_client_except_where_it_is_known_to() {
    let capture = fixture();
    let outcome = replay(&capture).await;
    let found = known(&report(&capture, &outcome));
    assert_eq!(found, KNOWN_DIFFERENCES, "{}", found.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "replays a real placed-call capture named by SNAK_PLACED_CALL_CAPTURE"]
async fn a_real_placed_capture_replays_and_lists_where_snak_differs() {
    let Some(dir) = std::env::var_os(PLACED_CAPTURE_ENV) else {
        println!("skipped: {PLACED_CAPTURE_ENV} unset");
        return;
    };
    let capture = Capture::load(std::path::Path::new(&dir)).unwrap_or_else(|e| panic!("{e}"));
    let outcome = replay(&capture).await;
    let names: Vec<&str> = capture.callbacks.iter().map(|c| c.name.as_str()).collect();
    println!("web client steps: {:?}", collapse(&capture.order()));
    println!("Snak steps:       {:?}", collapse(&outcome.order));
    println!("callbacks: {names:?}");
    println!(
        "callee: {}",
        if outcome.echo {
            "the sound test bot"
        } else {
            "not the sound test bot"
        }
    );
    println!(
        "recorded answer: parses {}, SDES {}, DTLS {}, setup {:?}",
        outcome.answer.parses, outcome.answer.sdes, outcome.answer.dtls, outcome.answer.setup
    );
    println!(
        "connected {}; heard each other {}; ended by hanging up {}",
        outcome.connected, outcome.heard, outcome.ended
    );
    let found = report(&capture, &outcome);
    for line in &found {
        println!("{line}");
    }
    println!(
        "the committed capture's known differences still hold: {}",
        known(&found) == KNOWN_DIFFERENCES
    );
    assert!(
        acknowledged_with_session_links(&outcome),
        "the acceptance wasn't acknowledged with the session's links"
    );
    assert!(outcome.connected, "media never connected");
    assert!(outcome.ended, "hanging up didn't end the call");
}
