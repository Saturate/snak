// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Whole calls without an account: [`CallControl`] drives a fake Teams
//! service on loopback, call events reach it through the push loop's own
//! frame reader, and a real media session plays the other person.

mod capture;
mod fake_teams;
mod far_end;
mod replay;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use snak_calls::media::ToneSource;
use snak_chat::{CallId, DeviceKind, Event};
use tokio::sync::mpsc;

use super::{CallControl, Devices, lock};
use crate::call_audio::{AnyMicrophone, LiveSink};
use crate::calls::{Callee, Reroute, TeamsCalls};
use crate::client::TeamsClient;
use crate::trouter::{
    EVT_CALL_ENDED, EVT_INCOMING_CALL, PushEvent, PushSession, call_push_for_tests,
    relayed_for_tests,
};
use fake_teams::{
    CONTROLLER_HOST, CONVERSATION_PATH, EPCONV_PATH, FLIGHTPROXY_HOST, FakeTeams, LEAVE_PATH,
    Scripted, Service, Token, controller, endpoint_state_path, flightproxy, region_gtms,
};
use far_end::{
    Ear, FAR_TONE_HZ, FarCall, FarEnd, Heard, Hum, Keys, NEAR_TONE_HZ, TEST_CAMERA,
    synthetic_camera,
};

const SURL: &str = "https://pub.trouter.teams.microsoft.com:3443/v4/f/test-session/";
const WAIT: Duration = Duration::from_secs(5);
/// How long a call may take to connect: a DTLS handshake whose first flight
/// was lost waits a second or more for its retransmit, longer on a slow
/// runner.
const CONNECT_WAIT: Duration = Duration::from_secs(20);
/// Frames of a tone each side must hear before it counts as heard: 200 ms.
const HEARD_FRAMES: usize = 10;
/// A second microphone the user can switch to, and the tone it hears.
const DESK_MICROPHONE: &str = "Desk microphone";
const DESK_TONE_HZ: f64 = 700.0;
/// How long the far end may take to get its first frames of a stream:
/// the two ends start sending at different moments, later on a busy runner.
const MUTED_STREAM_WAIT: Duration = Duration::from_secs(10);
/// Leaves time for something that shouldn't happen to show.
const QUIET: Duration = Duration::from_millis(300);

/// Snak's side of a test call, with fake devices and a rerouted service.
struct Snak {
    control: Arc<CallControl>,
    client: Arc<TeamsClient>,
    session: PushSession,
    events: mpsc::Receiver<Event>,
    /// What Snak's speaker played.
    heard: Heard,
    /// The name each microphone open asked for.
    microphones: Arc<Mutex<Vec<Option<String>>>>,
}

struct Setup {
    video: bool,
    answer_timeout: Duration,
    keep_alive: Option<Duration>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            video: false,
            answer_timeout: WAIT * 4,
            keep_alive: None,
        }
    }
}

fn snak(teams: &FakeTeams, setup: Setup) -> Snak {
    let heard = Heard::default();
    let ear = heard.clone();
    let microphones = Arc::new(Mutex::new(Vec::new()));
    let asked = microphones.clone();
    let mut control = CallControl::with_devices(Devices {
        microphone: Arc::new(move |_, name: Option<String>| {
            let hz = if name.as_deref() == Some(DESK_MICROPHONE) {
                DESK_TONE_HZ
            } else {
                NEAR_TONE_HZ
            };
            lock(&asked).push(name);
            Ok(Box::new(Hum(ToneSource::new(hz))) as AnyMicrophone)
        }),
        speaker: Arc::new(move |_, _| Ok(Box::new(Ear(ear.clone())) as Box<dyn LiveSink>)),
        camera: Arc::new(|_, clock, preview| synthetic_camera(clock, Some(preview))),
        resolve_camera: Arc::new(|_| Some("Synthetic camera".to_string())),
    });
    control.media_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    control.video = setup.video;
    control.answer_timeout = setup.answer_timeout;
    control.keep_alive_every = setup.keep_alive;
    let client = Arc::new(TeamsClient::signed_in_for_tests(
        "00000000-0000-0000-0000-00000000000a",
        "Test User",
    ));
    let calls = TeamsCalls::rerouted(
        client.clone(),
        Reroute {
            to: teams.addr(),
            region_gtms: region_gtms(),
        },
    )
    .expect("calls client");
    *lock(&control.calls) = Some(Arc::new(calls));
    let control = Arc::new(control);
    let (tx, events) = mpsc::channel(16);
    control.set_events(tx);
    Snak {
        control,
        client,
        session: PushSession::for_tests("endpoint-1", SURL),
        events,
        heard,
        microphones,
    }
}

impl Snak {
    /// Hands what the push loop read to [`CallControl`] the way
    /// `TeamsBackend` does, returning the rings raised for the app.
    async fn deliver(&self, pushed: Vec<PushEvent>) -> Vec<Event> {
        assert!(!pushed.is_empty(), "the push loop read nothing");
        let mut rings = Vec::new();
        for event in pushed {
            match event {
                PushEvent::IncomingCall(call) => self.control.rang(&call.call_id),
                PushEvent::IncomingOffer(offer) => {
                    let call_id = offer.call_id.clone();
                    rings.extend(self.control.keep_offer(*offer));
                    self.control.tell_caller_ringing(
                        &self.client,
                        Some(self.session.clone()),
                        &call_id,
                    );
                }
                PushEvent::CallStopped { call_id, reason } => {
                    self.control.on_call_stopped(&call_id, reason).await;
                }
                PushEvent::CallSignal(signal) => {
                    let (control, client) = (self.control.clone(), self.client.clone());
                    let session = Some(self.session.clone());
                    tokio::spawn(async move { control.on_signal(&client, session, signal).await });
                }
                _ => panic!("the push loop read something other than a call event"),
            }
        }
        rings
    }

    /// Teams POSTs `body` to one of our callback links.
    async fn signal(&self, link: &str, body: Value) {
        assert!(link.starts_with(SURL), "not one of our callbacks");
        self.deliver(relayed_for_tests(link, &body, true)).await;
    }

    async fn ring(&self, call_id: &str, payload: &Value) -> Vec<Event> {
        self.deliver(call_push_for_tests(
            &self.session,
            EVT_INCOMING_CALL,
            call_id,
            payload,
        ))
        .await
    }

    async fn stop_ringing(&self, call_id: &str) {
        let payload = json!({ "correlationId": call_id });
        self.deliver(call_push_for_tests(
            &self.session,
            EVT_CALL_ENDED,
            call_id,
            &payload,
        ))
        .await;
    }

    async fn next_event(&mut self) -> Event {
        tokio::time::timeout(WAIT, self.events.recv())
            .await
            .expect("an event in time")
            .expect("events open")
    }

    async fn connected(&mut self) -> (CallId, String) {
        let event = tokio::time::timeout(CONNECT_WAIT, self.events.recv())
            .await
            .expect("the call connects in time")
            .expect("events open");
        match event {
            Event::CallConnected { call, with } => (call, with),
            other => panic!("expected the call to connect, got {other:?}"),
        }
    }

    async fn ended(&mut self, id: &CallId) {
        match self.next_event().await {
            Event::CallEnded(call) => assert_eq!(&call, id),
            other => panic!("expected the call to end, got {other:?}"),
        }
    }

    fn has_call(&self) -> bool {
        lock(&self.control.active).is_some()
    }

    async fn answer(&self, call_id: &str) -> Result<(), snak_chat::ChatError> {
        self.control
            .answer(
                &self.client,
                Some(self.session.clone()),
                &CallId(call_id.into()),
            )
            .await
    }
}

async fn until(what: &str, check: impl Fn() -> bool) {
    until_within(WAIT, what, check).await;
}

async fn until_within(wait: Duration, what: &str, check: impl Fn() -> bool) {
    let started = Instant::now();
    while !check() {
        assert!(started.elapsed() < wait, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn assert_pitch(heard: &Heard, from: usize, hz: f64, who: &str) {
    let pitch = heard.pitch_since(from);
    assert!(
        (pitch - hz).abs() < hz * 0.1,
        "{who} heard {pitch:.0} Hz, not the {hz:.0} Hz tone"
    );
}

/// Each side hears the other's tone from now on.
async fn hear_each_other(snak: &Snak, far: &FarCall) {
    hear_each_other_within(WAIT, snak, far).await;
}

async fn hear_each_other_within(wait: Duration, snak: &Snak, far: &FarCall) {
    let (near_from, far_from) = (snak.heard.len(), far.heard.len());
    until_within(wait, "both sides to hear each other", || {
        far.heard.loud_since(far_from) >= HEARD_FRAMES
            && snak.heard.loud_since(near_from) >= HEARD_FRAMES
    })
    .await;
    assert_pitch(&far.heard, far_from, NEAR_TONE_HZ, "the far end");
    assert_pitch(&snak.heard, near_from, FAR_TONE_HZ, "Snak");
}

fn person(video: bool) -> Callee {
    Callee::Person {
        mri: "8:orgid:00000000-0000-0000-0000-00000000000b".into(),
        thread_id: "19:a_b@unq.gbl.spaces".into(),
        video,
    }
}

/// Places a call to a person; returns what went to `epconv`.
async fn place(snak: &Snak, teams: &FakeTeams) -> (CallId, fake_teams::Request) {
    let video = snak.control.video;
    let id = snak
        .control
        .place(
            &snak.client,
            Some(snak.session.clone()),
            person(video),
            "Maja".into(),
        )
        .await
        .expect("the call is placed");
    let epconv = teams.wait_for(EPCONV_PATH).await;
    teams.wait_for(&format!("{CONVERSATION_PATH}/add")).await;
    (id, epconv)
}

/// The far end picks up a placed call and answers its offer.
async fn accept_placed(
    snak: &mut Snak,
    teams: &FakeTeams,
    far: &mut FarEnd,
    id: &CallId,
    epconv: &fake_teams::Request,
) -> FarCall {
    let offer = epconv.sdp("/callInvitation/mediaContent/blob");
    let answer = far.answer(&offer);
    snak.signal(
        &epconv.link("/callInvitation/links/acceptance"),
        json!({
            "callAcceptance": {
                "mediaContent": { "blob": answer, "contentType": "application/sdp" },
                "links": {
                    "acknowledgement": flightproxy("/cc/v1/active/placed/ack"),
                    "callLeg": flightproxy("/cc/v1/active/placed/leg"),
                },
            },
        }),
    )
    .await;
    let far_call = far.connect(&offer, false).await;
    let (connected, with) = snak.connected().await;
    assert_eq!(&connected, id);
    assert_eq!(with, "Maja");
    let ack = teams.wait_for("/cc/v1/active/placed/ack").await;
    assert!(ack.body["callAcceptanceAcknowledgement"]["links"]["end"].is_string());
    teams.wait_for("/cc/v1/active/placed/leg").await;
    far_call
}

async fn place_and_connect(
    snak: &mut Snak,
    teams: &FakeTeams,
    far: &mut FarEnd,
) -> (CallId, FarCall) {
    let (id, epconv) = place(snak, teams).await;
    let far_call = accept_placed(snak, teams, far, &id, &epconv).await;
    (id, far_call)
}

/// A ring in the web client's shape: links to attach and refuse, no offer.
fn web_invite(call_id: &str, host: fn(&str) -> String, video: bool) -> Value {
    let link = |end: &str| host(&format!("/cc/v1/forked/{call_id}/{end}"));
    json!({
        "callNotification": {
            "from": { "id": "8:orgid:caller", "displayName": "Maja Holm" },
            "callModalities": modalities(video),
            "links": {
                "attach": link("attach"),
                "progress": link("progress"),
                "reject": link("reject"),
            },
            "mediaContent": null,
        },
        "conversationInvitation": {
            "conversationController": flightproxy(&format!("/conv/{call_id}")),
            "isMultiParty": false,
        },
        "debugContent": { "callId": call_id },
    })
}

fn modalities(video: bool) -> Value {
    if video {
        json!(["audio", "video"])
    } else {
        json!(["audio"])
    }
}

fn negotiation(offer: &str, answer_at: &str) -> Value {
    let video = offer.contains("m=video");
    json!({
        "mediaNegotiation": {
            "sender": null,
            "mediaContent": { "contentType": "application/sdp-ngc-0.5", "blob": offer, "newOffer": false },
            "callModalities": modalities(video),
            "links": { "mediaAnswer": flightproxy(answer_at) },
        },
        "debugContent": null,
    })
}

/// What an attached answer left behind for the rest of the test.
struct Attached {
    id: CallId,
    far: FarCall,
    far_offer: String,
    renegotiation: String,
    /// Our callback for the caller hanging up.
    end: String,
    answer: String,
}

/// Rings in the web client's shape, answers, and connects once the
/// caller's media arrives as a negotiation.
async fn answer_attached(
    snak: &mut Snak,
    teams: &FakeTeams,
    far: &mut FarEnd,
    call_id: &str,
) -> Attached {
    let video = snak.control.video;
    let invite = web_invite(call_id, flightproxy, video);
    assert!(snak.ring(call_id, &invite).await.is_empty());
    snak.answer(call_id).await.expect("answered");
    let attach = teams
        .wait_for(&format!("/cc/v1/forked/{call_id}/attach"))
        .await;
    assert_eq!(
        attach.body["additionalActions"][0]["url"],
        flightproxy(&format!("/conv/{call_id}"))
    );
    let accept = teams
        .wait_for(&format!("/cc/v1/incoming/{call_id}/accept"))
        .await;
    assert!(
        accept
            .sdp("/callAcceptance/mediaContent/blob")
            .contains("m=audio")
    );
    let renegotiation = accept.link("/callAcceptance/links/mediaRenegotiation");
    let far_offer = far.offer();
    snak.signal(
        &renegotiation,
        negotiation(&far_offer, "/cc/v1/negotiations/1/answer"),
    )
    .await;
    let answered = teams.wait_for("/cc/v1/negotiations/1/answer").await;
    let answer = answered.sdp("/mediaAnswer/mediaContent/blob");
    let far_call = far.connect(&answer, true).await;
    let (id, _) = snak.connected().await;
    assert_eq!(id.0, call_id);
    Attached {
        id,
        far: far_call,
        far_offer,
        renegotiation,
        end: attach.link("/attach/links/end"),
        answer,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_placed_call_carries_audio_both_ways_mutes_and_hangs_up() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let (id, far_call) = place_and_connect(&mut snak, &teams, &mut far).await;
    hear_each_other(&snak, &far_call).await;

    snak.control.set_muted(&id, true).expect("mute");
    until("the far end to hear silence", || {
        far_call.heard.quiet_for(HEARD_FRAMES)
    })
    .await;
    snak.control.set_muted(&id, false).expect("unmute");
    hear_each_other(&snak, &far_call).await;

    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    let end = teams.wait_for("/cc/v1/active/placed/leg/end").await;
    assert_eq!(end.token, Token::Bearer);
    assert!(!snak.has_call());
    let epconv = teams.find(EPCONV_PATH).expect("placed");
    assert_eq!(epconv.token, Token::Bearer);
    teams.assert_tokens_stayed_put();
    far_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attached_incoming_call_connects_on_the_callers_media_and_ends_when_they_hang_up() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-1").await;
    hear_each_other(&snak, &call.far).await;

    snak.signal(
        &call.end,
        json!({ "callEnd": { "code": 0, "subCode": 0, "phrase": "Bye" } }),
    )
    .await;
    snak.ended(&call.id).await;
    snak.stop_ringing("in-1").await;
    assert!(!snak.has_call());
    assert!(
        teams.find("/cc/v1/active/in-1/leg/end").is_none(),
        "the caller hung up, so there is nothing to tell Teams"
    );
    teams.assert_tokens_stayed_put();
    call.far.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_inline_offer_is_answered_then_accepted_and_hangs_up_through_its_end_link() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let far_offer = far.offer();
    let link = |end: &str| flightproxy(&format!("/cc/v1/inline/in-2/{end}"));
    let invite = json!({
        "callInvitation": {
            "from": { "id": "8:orgid:caller", "displayName": "Maja Holm" },
            "callModalities": ["Audio"],
            "links": {
                "acceptance": link("accept"),
                "mediaAnswer": link("mediaAnswer"),
                "end": link("end"),
            },
            "mediaContent": { "blob": far_offer, "contentType": "application/sdp" },
        },
        "debugContent": { "callId": "in-2" },
    });
    let rings = snak.ring("in-2", &invite).await;
    assert!(matches!(
        rings.as_slice(),
        [Event::IncomingCall { call, caller, group: false }] if call.0 == "in-2" && caller == "Maja Holm"
    ));
    snak.answer("in-2").await.expect("answered");
    let media_answer = teams.wait_for("/cc/v1/inline/in-2/mediaAnswer").await;
    let accept = teams.wait_for("/cc/v1/inline/in-2/accept").await;
    assert_eq!(
        teams
            .paths()
            .iter()
            .filter(|p| p.contains("/inline/"))
            .collect::<Vec<_>>(),
        [
            "/cc/v1/inline/in-2/mediaAnswer",
            "/cc/v1/inline/in-2/accept"
        ],
        "the answer goes before the acceptance"
    );
    assert_eq!(accept.body["acceptedCallModalities"], json!(["Audio"]));
    let answer = media_answer.sdp("/mediaContent/blob");
    let far_call = far.connect(&answer, true).await;
    let (id, _) = snak.connected().await;
    hear_each_other(&snak, &far_call).await;

    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    teams.wait_for("/cc/v1/inline/in-2/end").await;
    teams.assert_tokens_stayed_put();
    far_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn declining_posts_the_rejection_with_the_skype_token_off_flightproxy() {
    let teams = FakeTeams::start();
    let snak = snak(&teams, Setup::default());
    assert!(
        snak.ring("in-3", &web_invite("in-3", controller, false))
            .await
            .is_empty()
    );
    snak.control
        .decline(&snak.client, &CallId("in-3".into()))
        .await
        .expect("declined");
    let reject = teams.wait_for("/cc/v1/forked/in-3/reject").await;
    assert_eq!(reject.host, CONTROLLER_HOST);
    assert_eq!(reject.token, Token::Skype);
    assert_eq!(reject.body["sessionRejection"]["code"], 603);
    assert!(
        snak.answer("in-3").await.is_err(),
        "a declined call stops ringing"
    );
    assert!(teams.find("/cc/v1/forked/in-3/attach").is_none());
    teams.assert_tokens_stayed_put();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_the_caller_hangs_up_while_ringing_can_no_longer_be_answered() {
    let teams = FakeTeams::start();
    let snak = snak(&teams, Setup::default());
    snak.ring("in-4", &web_invite("in-4", flightproxy, false))
        .await;
    snak.stop_ringing("in-4").await;
    let error = snak.answer("in-4").await.expect_err("stopped ringing");
    assert!(error.to_string().contains("stopped ringing"), "{error}");
    assert!(!snak.has_call());
    teams.wait_for("/cc/v1/forked/in-4/progress").await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(
        teams.paths(),
        ["/cc/v1/forked/in-4/progress"],
        "only the ringing went to Teams"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answered_call_whose_media_never_comes_hangs_up_through_teams() {
    let teams = FakeTeams::start();
    let mut snak = snak(
        &teams,
        Setup {
            answer_timeout: Duration::from_millis(300),
            ..Setup::default()
        },
    );
    snak.ring("in-5", &web_invite("in-5", flightproxy, false))
        .await;
    snak.answer("in-5").await.expect("answered");
    teams.wait_for("/cc/v1/incoming/in-5/accept").await;
    snak.ended(&CallId("in-5".into())).await;
    let end = teams.wait_for("/cc/v1/active/in-5/leg/end").await;
    assert_eq!(end.host, FLIGHTPROXY_HOST);
    assert!(!snak.has_call());
    teams.assert_tokens_stayed_put();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_placed_call_nobody_picks_up_ends_after_the_answer_timeout() {
    let teams = FakeTeams::start();
    let mut snak = snak(
        &teams,
        Setup {
            answer_timeout: Duration::from_millis(300),
            ..Setup::default()
        },
    );
    let id = snak
        .control
        .place(
            &snak.client,
            Some(snak.session.clone()),
            person(false),
            "Maja".into(),
        )
        .await
        .expect("placed");
    snak.ended(&id).await;
    assert!(!snak.has_call());
    teams.assert_tokens_stayed_put();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_goes_both_ways_once_the_camera_is_on() {
    let teams = FakeTeams::start();
    let mut snak = snak(
        &teams,
        Setup {
            video: true,
            ..Setup::default()
        },
    );
    let mut far = FarEnd::new(true).await;
    let (id, far_call) = place_and_connect(&mut snak, &teams, &mut far).await;
    let epconv = teams.find(EPCONV_PATH).expect("placed");
    assert!(
        epconv
            .sdp("/callInvitation/mediaContent/blob")
            .contains("m=video")
    );
    hear_each_other(&snak, &far_call).await;

    snak.control.set_camera(&id, true).await.expect("camera on");
    until("the far end to decode Snak's camera", || {
        far_call.picture.get().is_some()
    })
    .await;
    let picture = far_call.picture.get().expect("a picture");
    assert_eq!(
        (picture.width as usize, picture.height as usize),
        (TEST_CAMERA.width, TEST_CAMERA.height)
    );
    until("Snak to decode the far end's camera", || {
        snak.control.remote_picture(&id).is_some()
    })
    .await;
    until("the self-view", || {
        snak.control.local_picture(&id).is_some()
    })
    .await;

    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    teams.assert_tokens_stayed_put();
    far_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renegotiation_with_the_same_media_is_answered_alike_and_audio_keeps_flowing() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-6").await;
    hear_each_other(&snak, &call.far).await;

    snak.signal(
        &call.renegotiation,
        negotiation(&call.far_offer, "/cc/v1/negotiations/2/answer"),
    )
    .await;
    let again = teams.wait_for("/cc/v1/negotiations/2/answer").await;
    assert_eq!(again.sdp("/mediaAnswer/mediaContent/blob"), call.answer);
    hear_each_other(&snak, &call.far).await;
    assert_eq!(
        teams
            .paths()
            .iter()
            .filter(|p| p.contains("/accept"))
            .count(),
        1
    );

    snak.control
        .hang_up(&snak.client, &call.id)
        .await
        .expect("hung up");
    snak.ended(&call.id).await;
    teams.wait_for("/cc/v1/active/in-6/leg/end").await;
    teams.assert_tokens_stayed_put();
    call.far.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answered_video_call_takes_the_callers_video_and_sends_the_camera() {
    let teams = FakeTeams::start();
    let mut snak = snak(
        &teams,
        Setup {
            video: true,
            ..Setup::default()
        },
    );
    let mut far = FarEnd::new(true).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-7").await;
    let accept = teams.find("/cc/v1/incoming/in-7/accept").expect("accepted");
    assert!(
        accept
            .sdp("/callAcceptance/mediaContent/blob")
            .contains("m=video")
    );
    assert!(snak_calls::sdp::accepts_video(&call.answer));
    hear_each_other(&snak, &call.far).await;

    until("Snak to decode the caller's camera", || {
        snak.control.remote_picture(&call.id).is_some()
    })
    .await;
    snak.control
        .set_camera(&call.id, true)
        .await
        .expect("camera on");
    until("the caller to decode Snak's camera", || {
        call.far.picture.get().is_some()
    })
    .await;

    snak.control
        .hang_up(&snak.client, &call.id)
        .await
        .expect("hung up");
    snak.ended(&call.id).await;
    teams.assert_tokens_stayed_put();
    call.far.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mute_while_ringing_holds_once_the_far_end_picks_up() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let (id, epconv) = place(&snak, &teams).await;
    snak.control.set_muted(&id, true).expect("mute");
    let far_call = accept_placed(&mut snak, &teams, &mut far, &id, &epconv).await;
    let from = snak.heard.len();
    until("Snak to hear the far end", || {
        snak.heard.loud_since(from) >= HEARD_FRAMES
    })
    .await;
    until_within(
        MUTED_STREAM_WAIT,
        "the far end to get Snak's muted stream",
        || far_call.heard.len() >= HEARD_FRAMES,
    )
    .await;
    assert_eq!(far_call.heard.loud_since(0), 0, "a muted call sent sound");
    snak.control.set_muted(&id, false).expect("unmute");
    hear_each_other(&snak, &far_call).await;
    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    far_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_placed_call_the_callee_declines_ends_without_a_hang_up() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let (id, epconv) = place(&snak, &teams).await;
    snak.signal(
        &epconv.link("/callInvitation/links/end"),
        json!({ "sessionRejection": { "code": 603, "subCode": 0, "phrase": "Declined" } }),
    )
    .await;
    snak.ended(&id).await;
    assert!(!snak.has_call());
    assert_eq!(teams.paths().len(), 3, "{:?}", teams.paths());
    teams.assert_tokens_stayed_put();
}

/// The participant ids we spoke as in `body`: those next to our endpoint.
fn our_participant_ids(body: &Value) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![body];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(map) => {
                if map.get("endpointId").and_then(Value::as_str) == Some("endpoint-1")
                    && let Some(id) = map.get("participantId").and_then(Value::as_str)
                {
                    found.push(id.to_string());
                }
                stack.extend(map.values());
            }
            Value::Array(items) => stack.extend(items),
            _ => {}
        }
    }
    found
}

fn keep_alives(teams: &FakeTeams, leg: &str) -> Vec<fake_teams::Request> {
    teams
        .all(leg)
        .into_iter()
        .filter(|r| r.body == json!({ "callParticipantUpdate": {} }))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_active_call_is_kept_alive_at_the_interval_until_it_is_hung_up() {
    let every = Duration::from_millis(100);
    let teams = FakeTeams::start();
    let mut snak = snak(
        &teams,
        Setup {
            keep_alive: Some(every),
            ..Setup::default()
        },
    );
    let mut far = FarEnd::new(false).await;
    let (id, far_call) = place_and_connect(&mut snak, &teams, &mut far).await;
    let leg = "/cc/v1/active/placed/leg";
    until("three keep-alives", || keep_alives(&teams, leg).len() >= 3).await;
    let sent = keep_alives(&teams, leg);
    for pair in sent.windows(2) {
        let gap = pair[1].at.duration_since(pair[0].at);
        assert!(
            gap >= every.mul_f64(0.8),
            "keep-alives {gap:?} apart, not every {every:?}"
        );
    }
    assert!(sent.iter().all(|r| r.token == Token::Bearer));

    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    let at_hang_up = keep_alives(&teams, leg).len();
    tokio::time::sleep(every * 4).await;
    assert_eq!(
        keep_alives(&teams, leg).len(),
        at_hang_up,
        "the hang-up stops the keep-alive"
    );
    teams.assert_tokens_stayed_put();
    far_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connected_placed_call_hangs_up_by_leaving_when_teams_gave_a_leave_link() {
    let teams = FakeTeams::start_with(Service {
        leave: true,
        ..Service::default()
    });
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let (id, far_call) = place_and_connect(&mut snak, &teams, &mut far).await;
    hear_each_other(&snak, &far_call).await;

    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    let leave = teams.wait_for(LEAVE_PATH).await;
    assert_eq!(leave.body["callTransactionEnd"]["code"], 0);
    let epconv = teams.find(EPCONV_PATH).expect("placed");
    assert_eq!(
        our_participant_ids(&leave.body),
        our_participant_ids(&epconv.body)[..1],
        "the call is left as the participant that placed it"
    );
    tokio::time::sleep(QUIET).await;
    assert!(
        teams.find("/cc/v1/active/placed/leg/end").is_none(),
        "leaving worked, so the leg's end isn't needed"
    );
    teams.assert_tokens_stayed_put();
    far_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hanging_up_a_placed_call_that_still_rings_calls_it_off() {
    let teams = FakeTeams::start_with(Service {
        leave: true,
        ..Service::default()
    });
    let mut snak = snak(&teams, Setup::default());
    let (id, _) = place(&snak, &teams).await;
    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    let leave = teams.wait_for(LEAVE_PATH).await;
    assert_eq!(
        leave.body["callTransactionEnd"]["code"], 487,
        "a call nobody answered is cancelled"
    );
    assert!(!snak.has_call());
    teams.assert_tokens_stayed_put();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hanging_up_a_ringing_placed_call_without_a_leave_link_stays_local() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let (id, _) = place(&snak, &teams).await;
    let before = teams.paths();
    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(teams.paths(), before);
    assert!(!snak.has_call());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_participant_id_carries_a_call_from_ringing_to_its_renegotiations() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-8").await;
    snak.signal(
        &call.renegotiation,
        negotiation(&call.far_offer, "/cc/v1/negotiations/2/answer"),
    )
    .await;
    teams.wait_for("/cc/v1/negotiations/2/answer").await;

    let mut ids = Vec::new();
    for path in [
        "/cc/v1/forked/in-8/progress",
        "/cc/v1/forked/in-8/attach",
        "/cc/v1/incoming/in-8/accept",
        "/cc/v1/negotiations/1/answer",
        "/cc/v1/negotiations/2/answer",
    ] {
        let request = teams.find(path).expect("posted");
        let found = our_participant_ids(&request.body);
        assert!(!found.is_empty(), "{path} names no participant of ours");
        ids.extend(found);
    }
    ids.dedup();
    assert_eq!(ids.len(), 1, "more than one participant id: {ids:?}");

    snak.control
        .hang_up(&snak.client, &call.id)
        .await
        .expect("hung up");
    snak.ended(&call.id).await;
    call.far.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renegotiation_that_rekeys_and_moves_the_far_end_keeps_audio_flowing() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-9").await;
    hear_each_other(&snak, &call.far).await;
    call.far.media.stop().await;

    let mut moved = FarEnd::new(false).await;
    let moved_offer = moved.offer();
    assert_ne!(moved_offer, call.far_offer);
    snak.signal(
        &call.renegotiation,
        negotiation(&moved_offer, "/cc/v1/negotiations/2/answer"),
    )
    .await;
    let answered = teams.wait_for("/cc/v1/negotiations/2/answer").await;
    let moved_call = moved
        .connect(&answered.sdp("/mediaAnswer/mediaContent/blob"), true)
        .await;
    hear_each_other(&snak, &moved_call).await;
    assert!(snak.has_call(), "the call survived the move");

    snak.control
        .hang_up(&snak.client, &call.id)
        .await
        .expect("hung up");
    snak.ended(&call.id).await;
    teams.assert_tokens_stayed_put();
    moved_call.media.stop().await;
}

fn group_invite(call_id: &str) -> Value {
    let mut invite = web_invite(call_id, flightproxy, false);
    invite["conversationInvitation"]["isMultiParty"] = json!(true);
    invite
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ringing_is_reported_once_for_a_one_to_one_call_and_never_for_a_group() {
    let teams = FakeTeams::start();
    let snak = snak(&teams, Setup::default());
    let invite = web_invite("in-10", flightproxy, false);
    snak.ring("in-10", &invite).await;
    snak.ring("in-10", &invite).await;
    let progress = teams.wait_for("/cc/v1/forked/in-10/progress").await;
    assert_eq!(progress.body["callProgress"]["status"], "ringing");
    assert_eq!(our_participant_ids(&progress.body).len(), 1);

    snak.ring("grp-1", &group_invite("grp-1")).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(teams.all("/cc/v1/forked/in-10/progress").len(), 1);
    assert!(
        teams.find("/cc/v1/forked/grp-1/progress").is_none(),
        "Snak can't answer a group call, so it doesn't say it rings"
    );
    teams.assert_tokens_stayed_put();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switching_the_microphone_mid_call_keeps_the_far_end_hearing() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let (id, far_call) = place_and_connect(&mut snak, &teams, &mut far).await;
    hear_each_other(&snak, &far_call).await;

    snak.control
        .set_device(DeviceKind::Microphone, Some(DESK_MICROPHONE.into()))
        .await
        .expect("switched");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let from = far_call.heard.len();
    until("the far end to hear the desk microphone", || {
        far_call.heard.loud_since(from) >= HEARD_FRAMES
    })
    .await;
    assert_pitch(&far_call.heard, from, DESK_TONE_HZ, "the far end");
    assert_eq!(
        *lock(&snak.microphones),
        [None, Some(DESK_MICROPHONE.to_string())]
    );
    let near_from = snak.heard.len();
    until("Snak to keep hearing the far end", || {
        snak.heard.loud_since(near_from) >= HEARD_FRAMES
    })
    .await;

    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    far_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_mute_report_holds_up_the_acceptance_only_briefly() {
    let stall = Duration::from_secs(20);
    let teams = FakeTeams::start_with(Service {
        script: Arc::new(Mutex::new(vec![Scripted {
            method: "POST".into(),
            path: endpoint_state_path("in-11"),
            status: 200,
            body: Value::Null,
            stall,
        }])),
        ..Service::default()
    });
    let snak = snak(&teams, Setup::default());
    snak.ring("in-11", &web_invite("in-11", flightproxy, false))
        .await;
    let started = Instant::now();
    snak.answer("in-11").await.expect("answered");
    teams.wait_for("/cc/v1/incoming/in-11/accept").await;
    let took = started.elapsed();
    assert!(
        took >= super::MUTE_REPORT_TIMEOUT,
        "the mute report never stalled, so the timeout went untested"
    );
    assert!(
        took < Duration::from_secs(8),
        "the acceptance waited {took:?} on the mute report"
    );
}

fn fingerprint_and_setup(sdp: &str) -> (usize, Vec<&str>) {
    let fingerprints = sdp
        .lines()
        .filter(|l| l.starts_with("a=fingerprint:sha-256 "))
        .count();
    let setups = sdp
        .lines()
        .filter_map(|l| l.strip_prefix("a=setup:"))
        .collect();
    (fingerprints, setups)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dtls_only_caller_gets_our_fingerprint_and_audio_flows_once_the_handshake_is_done() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-d1").await;
    let accept = teams
        .find("/cc/v1/incoming/in-d1/accept")
        .expect("accepted")
        .sdp("/callAcceptance/mediaContent/blob");
    assert!(accept.contains("a=crypto:"), "our offer keeps SDES too");
    assert_eq!(fingerprint_and_setup(&accept), (1, vec!["active"]));
    assert!(!call.far_offer.contains("a=crypto:"));
    assert_eq!(fingerprint_and_setup(&call.far_offer).1, ["passive"]);
    assert!(!call.answer.contains("a=crypto:"));
    assert_eq!(fingerprint_and_setup(&call.answer), (1, vec!["active"]));
    hear_each_other(&snak, &call.far).await;

    snak.signal(
        &call.renegotiation,
        negotiation(&call.far_offer, "/cc/v1/negotiations/2/answer"),
    )
    .await;
    let again = teams.wait_for("/cc/v1/negotiations/2/answer").await;
    assert_eq!(
        again.sdp("/mediaAnswer/mediaContent/blob"),
        call.answer,
        "the same fingerprint and setup keep the association"
    );
    hear_each_other(&snak, &call.far).await;

    snak.control
        .hang_up(&snak.client, &call.id)
        .await
        .expect("hung up");
    snak.ended(&call.id).await;
    teams.assert_tokens_stayed_put();
    call.far.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_placed_call_answered_dtls_only_runs_the_handshake_as_the_server() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let (id, epconv) = place(&snak, &teams).await;
    let offer = epconv.sdp("/callInvitation/mediaContent/blob");
    assert!(offer.contains("a=crypto:"));
    assert_eq!(fingerprint_and_setup(&offer), (1, vec!["actpass"]));
    let far_call = accept_placed(&mut snak, &teams, &mut far, &id, &epconv).await;
    hear_each_other(&snak, &far_call).await;

    snak.control
        .hang_up(&snak.client, &id)
        .await
        .expect("hung up");
    snak.ended(&id).await;
    far_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renegotiation_to_a_new_dtls_certificate_runs_a_new_handshake_and_audio_keeps_flowing() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-d2").await;
    hear_each_other(&snak, &call.far).await;
    call.far.media.stop().await;

    let mut moved = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let moved_offer = moved.offer();
    assert_ne!(moved.identity().fingerprint(), far.identity().fingerprint());
    snak.signal(
        &call.renegotiation,
        negotiation(&moved_offer, "/cc/v1/negotiations/2/answer"),
    )
    .await;
    let answered = teams.wait_for("/cc/v1/negotiations/2/answer").await;
    let moved_call = moved
        .connect(&answered.sdp("/mediaAnswer/mediaContent/blob"), true)
        .await;
    hear_each_other_within(CONNECT_WAIT, &snak, &moved_call).await;
    assert!(snak.has_call(), "the call survived the new handshake");

    snak.control
        .hang_up(&snak.client, &call.id)
        .await
        .expect("hung up");
    snak.ended(&call.id).await;
    moved_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_whose_certificate_does_not_match_its_fingerprint_is_hung_up() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let impostor = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let invite = web_invite("in-d3", flightproxy, false);
    snak.ring("in-d3", &invite).await;
    snak.answer("in-d3").await.expect("answered");
    let accept = teams.wait_for("/cc/v1/incoming/in-d3/accept").await;
    let offer = far.offer().replace(
        &far.identity().fingerprint().sdp_value(),
        &impostor.identity().fingerprint().sdp_value(),
    );
    snak.signal(
        &accept.link("/callAcceptance/links/mediaRenegotiation"),
        negotiation(&offer, "/cc/v1/negotiations/1/answer"),
    )
    .await;
    let answered = teams.wait_for("/cc/v1/negotiations/1/answer").await;
    let far_call = far
        .connect(&answered.sdp("/mediaAnswer/mediaContent/blob"), true)
        .await;
    let event = tokio::time::timeout(CONNECT_WAIT, snak.events.recv())
        .await
        .expect("an event in time")
        .expect("events open");
    assert!(
        matches!(event, Event::CallEnded(ref call) if call.0 == "in-d3"),
        "expected the call to end, got {event:?}"
    );
    assert!(!snak.has_call());
    assert_eq!(far_call.heard.loud_since(0), 0, "no media went out");
    far_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dtls_only_video_call_takes_the_callers_video_and_sends_the_camera() {
    let teams = FakeTeams::start();
    let mut snak = snak(
        &teams,
        Setup {
            video: true,
            ..Setup::default()
        },
    );
    let mut far = FarEnd::keyed(true, Keys::DtlsOnly).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-d4").await;
    assert!(snak_calls::sdp::accepts_video(&call.answer));
    assert_eq!(
        fingerprint_and_setup(&call.answer),
        (2, vec!["active", "active"])
    );
    hear_each_other(&snak, &call.far).await;
    until_within(CONNECT_WAIT, "Snak to decode the caller's camera", || {
        snak.control.remote_picture(&call.id).is_some()
    })
    .await;
    snak.control
        .set_camera(&call.id, true)
        .await
        .expect("camera on");
    until_within(CONNECT_WAIT, "the caller to decode Snak's camera", || {
        call.far.picture.get().is_some()
    })
    .await;

    snak.control
        .hang_up(&snak.client, &call.id)
        .await
        .expect("hung up");
    snak.ended(&call.id).await;
    call.far.media.stop().await;
}

async fn ends_within(snak: &mut Snak, id: &CallId, wait: Duration) {
    let event = tokio::time::timeout(wait, snak.events.recv())
        .await
        .expect("an event in time")
        .expect("events open");
    assert!(
        matches!(event, Event::CallEnded(ref call) if call == id),
        "expected the call to end, got {event:?}"
    );
}

/// `offer` with an SDES key added to its audio m-line.
fn with_sdes_on_audio(offer: &str) -> String {
    let crypto = snak_calls::sdp::generate_crypto_line();
    let mut out = String::new();
    for line in offer.lines() {
        out.push_str(line);
        out.push_str("\r\n");
        if line.starts_with("m=audio") {
            out.push_str(&crypto);
            out.push_str("\r\n");
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dtls_call_re_offered_both_keys_keeps_answering_with_dtls() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-m1").await;
    hear_each_other(&snak, &call.far).await;

    snak.signal(
        &call.renegotiation,
        negotiation(
            &with_sdes_on_audio(&call.far_offer),
            "/cc/v1/negotiations/2/answer",
        ),
    )
    .await;
    let again = teams.wait_for("/cc/v1/negotiations/2/answer").await;
    assert_eq!(
        again.sdp("/mediaAnswer/mediaContent/blob"),
        call.answer,
        "the running DTLS stream stays on DTLS"
    );
    hear_each_other(&snak, &call.far).await;
    assert!(snak.has_call());

    snak.control
        .hang_up(&snak.client, &call.id)
        .await
        .expect("hung up");
    snak.ended(&call.id).await;
    call.far.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_sdes_call_re_offered_dtls_only_ends_instead_of_going_mute() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::new(false).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-m2").await;
    hear_each_other(&snak, &call.far).await;

    let mut dtls = FarEnd::keyed(false, Keys::DtlsOnly).await;
    snak.signal(
        &call.renegotiation,
        negotiation(&dtls.offer(), "/cc/v1/negotiations/2/answer"),
    )
    .await;
    ends_within(&mut snak, &call.id, CONNECT_WAIT).await;
    assert!(!snak.has_call());
    assert!(
        teams.find("/cc/v1/negotiations/2/answer").is_none(),
        "no answer promised keys Snak can't use"
    );
    call.far.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_quick_renegotiations_whose_second_certificate_is_wrong_end_the_call() {
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-m3").await;
    hear_each_other(&snak, &call.far).await;
    call.far.media.stop().await;

    let mut moved = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let impostor = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let first = moved.offer();
    let second = first.replace(
        &moved.identity().fingerprint().sdp_value(),
        &impostor.identity().fingerprint().sdp_value(),
    );
    snak.signal(
        &call.renegotiation,
        negotiation(&first, "/cc/v1/negotiations/2/answer"),
    )
    .await;
    snak.signal(
        &call.renegotiation,
        negotiation(&second, "/cc/v1/negotiations/3/answer"),
    )
    .await;
    let answered = teams.wait_for("/cc/v1/negotiations/3/answer").await;
    let moved_call = moved
        .connect(&answered.sdp("/mediaAnswer/mediaContent/blob"), true)
        .await;
    ends_within(&mut snak, &call.id, CONNECT_WAIT).await;
    assert!(!snak.has_call());
    moved_call.media.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_certificate_that_fails_after_a_same_fingerprint_follow_up_offer_still_ends_the_call()
{
    let teams = FakeTeams::start();
    let mut snak = snak(&teams, Setup::default());
    let mut far = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let call = answer_attached(&mut snak, &teams, &mut far, "in-m4").await;
    hear_each_other(&snak, &call.far).await;
    call.far.media.stop().await;

    let mut moved = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let impostor = FarEnd::keyed(false, Keys::DtlsOnly).await;
    let lying = moved.offer().replace(
        &moved.identity().fingerprint().sdp_value(),
        &impostor.identity().fingerprint().sdp_value(),
    );
    snak.signal(
        &call.renegotiation,
        negotiation(&lying, "/cc/v1/negotiations/2/answer"),
    )
    .await;
    let answered = teams.wait_for("/cc/v1/negotiations/2/answer").await;
    snak.signal(
        &call.renegotiation,
        negotiation(&lying, "/cc/v1/negotiations/3/answer"),
    )
    .await;
    teams.wait_for("/cc/v1/negotiations/3/answer").await;
    let moved_call = moved
        .connect(&answered.sdp("/mediaAnswer/mediaContent/blob"), true)
        .await;
    ends_within(&mut snak, &call.id, CONNECT_WAIT).await;
    assert!(!snak.has_call());
    moved_call.media.stop().await;
}
