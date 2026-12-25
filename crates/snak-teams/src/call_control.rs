// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! One call at a time, from placing or answering it to hanging up: builds
//! the offer or answer, drives [`TeamsCalls`], runs ICE once both sides
//! know each other's media, and starts the media session. Keeps ringing
//! calls answerable until they stop ringing. Turns call signals into
//! [`Event::CallConnected`] and [`Event::CallEnded`].

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use reqwest::Url;
use snak_calls::camera::CameraSource;
use snak_calls::decode::{DecodingSink, LatestPicture, Picture};
use snak_calls::devices::{EchoReference, Microphone, Speaker};
use snak_calls::encode::EncoderSettings;
use snak_calls::ice::{self, IceAgent, IceCandidate, IceCredentials};
use snak_calls::media::{
    AudioSink, AudioSource, MediaSession, SessionConfig, SilenceSource, SwitchedSource, ToneSource,
    VideoConfig, VideoSink, VideoSwitch, VideoTransport,
};
use snak_calls::sdp;
use snak_calls::srtp::{self, SrtpKeyingMaterial};
use snak_calls::turn::{RelayConfig, TurnTransport, gather_relay_candidate};
use snak_calls::video::{self, AccessUnit, SvcConfig, VideoClock, Wrapping};
use snak_chat::{CallId, ChatError, Event};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::call_audio::{CallSource, MicSlot};
use crate::calls::{
    Acceptance, AttachedCall, CallSignal, Callee, IncomingOffer, Negotiation, TeamsCalls,
};
use crate::client::TeamsClient;
use crate::error::CoreError;
use crate::trouter::{CallStopReason, PushSession, random_uuid};

/// How long a placed call may go unanswered, or an answered one wait for
/// the caller's media, before Snak gives up.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a ringing call stays answerable; the app stops ringing after
/// the same time.
const RING_TIMEOUT: Duration = Duration::from_secs(60);
/// Ringing calls kept at once; the oldest goes first.
const OFFERS_KEPT: usize = 8;
/// Without a microphone the sound test bot gets a tone it can echo back;
/// people get silence.
const SOUND_TEST_TONE_HZ: f64 = 440.0;
/// A received frame louder than this counts as heard.
const HEARD_LEVEL: i16 = 1_000;
const SOUND_TEST: &str = "Sound test";
/// Offering video to Teams is unproven against a live call, so it stays
/// off unless `SNAK_CALL_VIDEO=1` asks for it.
pub(crate) fn offer_video() -> bool {
    std::env::var_os("SNAK_CALL_VIDEO").is_some_and(|v| v == "1")
}

/// Where a call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Waiting for the far end: to pick up a placed call, or to send its
    /// media for one we accepted with our own offer.
    Ringing,
    /// Accepted; ICE and media are starting.
    Connecting,
    Connected,
}

/// What a call signal asks for, given where the call is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Ignore,
    Connect,
    /// Answer the far end's new media on the running call, keeping ours.
    Renegotiate,
    End,
}

/// Who started a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    /// Placed from Snak: the far end's media comes with its acceptance.
    Placed,
    /// Answered in Snak: the caller's media comes as a negotiation.
    Answered,
}

/// The call state machine, without the sockets: what to do with `signal`
/// when the active call is at `stage` (`None` when there is none). Only an
/// answered call waits for the far end's media in a negotiation; a placed
/// one still waits for the acceptance, which confirms the call.
pub(crate) fn step(call: Option<(Stage, Direction)>, signal: &CallSignal) -> Step {
    match (call, signal) {
        (None, _) => Step::Ignore,
        (Some((Stage::Ringing, _)), CallSignal::Accepted(_)) => Step::Connect,
        (Some((Stage::Ringing, Direction::Answered)), CallSignal::Negotiation(_)) => Step::Connect,
        (Some(_), CallSignal::Accepted(_)) => Step::Ignore,
        (Some(_), CallSignal::Negotiation(_)) => Step::Renegotiate,
        (Some(_), CallSignal::Rejected(_) | CallSignal::Ended(_)) => Step::End,
        (Some(_), CallSignal::Other(_)) => Step::Ignore,
    }
}

struct Active {
    id: CallId,
    with: String,
    tone: bool,
    stage: Stage,
    socket: Arc<UdpSocket>,
    local_key: SrtpKeyingMaterial,
    local_ice: IceCredentials,
    local_ip: String,
    audio_port: u16,
    /// The crypto line `local_key` came from, repeated in every answer.
    audio_crypto: String,
    audio_candidates: Vec<IceCandidate>,
    direction: Direction,
    end: Option<Url>,
    /// Where to turn the leg down when there is no `end` link to hang up.
    reject: Option<Url>,
    /// What the far end's media looked like when the session started.
    remote: Option<RemoteSummary>,
    media: Option<MediaSession>,
    muted: bool,
    /// Opened on the first unmute once the call is answered, then kept.
    microphone: MicSlot,
    /// What the speaker played, for the microphone's echo canceller.
    echo: EchoReference,
    heard: Arc<AtomicU64>,
    video: Option<LocalVideo>,
    /// The answer took video and its ICE connected, so the session sends
    /// whatever the camera switch holds.
    video_up: bool,
    /// The audio SSRC our offer advertised, if it advertised one.
    audio_ssrc: Option<u32>,
}

impl Active {
    /// Keeps the started media and applies the mute state as it is now:
    /// it may have changed while media was starting, when there was no
    /// session yet to tell.
    fn install_media(&mut self, media: MediaSession) {
        media.set_muted(self.muted);
        if wants_microphone(Stage::Connected, self.muted) {
            open_microphone(&self.microphone, &self.echo);
        }
        self.media = Some(media);
        self.stage = Stage::Connected;
    }
}

/// Our side of the video m-line: Teams gives it its own port, ICE and key.
struct LocalVideo {
    socket: Arc<UdpSocket>,
    port: u16,
    ice: IceCredentials,
    key: SrtpKeyingMaterial,
    crypto_line: String,
    candidates: Vec<IceCandidate>,
    seen: Arc<VideoCounts>,
    picture: LatestPicture,
    /// First SSRC of the range our offer advertised for video.
    ssrc: u32,
    /// Empty until the user turns the camera on.
    camera: VideoSwitch<CameraSource>,
    self_view: LatestPicture,
    /// One timeline for every camera this call opens, so turning it off
    /// and on doesn't jump the far end's timestamps.
    clock: Arc<VideoClock>,
    /// Grows with every on or off, so a slow open that finishes after the
    /// user changed their mind is thrown away.
    camera_generation: u64,
    camera_wanted: bool,
}

#[derive(Default)]
struct VideoCounts {
    frames: AtomicU64,
    keyframes: AtomicU64,
}

/// Stands in for a decoder: counts what arrives, so a call's log shows
/// whether the far end's video got through.
struct CountingSink {
    seen: Arc<VideoCounts>,
}

impl CountingSink {
    fn record(&self, unit: &AccessUnit) {
        self.seen.frames.fetch_add(1, Ordering::Relaxed);
        if unit.is_keyframe() {
            self.seen.keyframes.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl VideoSink for CountingSink {
    fn show(&mut self, unit: AccessUnit) {
        self.record(&unit);
    }
}

/// Counts what arrives for the log and decodes it for the call view.
struct VideoTee {
    counts: CountingSink,
    decoder: Option<DecodingSink>,
}

impl VideoSink for VideoTee {
    fn show(&mut self, unit: AccessUnit) {
        self.counts.record(&unit);
        if let Some(decoder) = self.decoder.as_mut() {
            decoder.show(unit);
        }
    }
}

/// Counts frames loud enough to be someone talking (or the echo of our tone).
struct LevelSink {
    heard: Arc<AtomicU64>,
}

impl AudioSink for LevelSink {
    fn play(&mut self, frame: Vec<i16>) {
        if frame.iter().any(|s| s.saturating_abs() > HEARD_LEVEL) {
            self.heard.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Plays the far end on the speaker, when there is one, and counts what
/// was heard for the log.
struct CallSink {
    level: LevelSink,
    speaker: Option<Speaker>,
}

impl AudioSink for CallSink {
    fn play(&mut self, frame: Vec<i16>) {
        self.level.play(frame.clone());
        if self.speaker.as_ref().is_some_and(Speaker::is_lost) {
            tracing::warn!("call: speaker lost; the far end is no longer played");
            self.speaker = None;
        }
        if let Some(speaker) = self.speaker.as_mut() {
            speaker.play(frame);
        }
    }
}

/// Whether the microphone should be open: unmuted, and the far end has
/// answered, so it isn't on while the call rings.
fn wants_microphone(stage: Stage, muted: bool) -> bool {
    !muted && stage != Stage::Ringing
}

fn open_microphone(slot: &MicSlot, echo: &EchoReference) {
    let echo = echo.clone();
    slot.ensure_open(move || Microphone::open(echo).map_err(|e| e.to_string()));
}

/// Opens a camera on a call's clock, writing the self-view as it goes.
/// Blocks, possibly for as long as the system's permission prompt.
type CameraOpener =
    Arc<dyn Fn(Arc<VideoClock>, LatestPicture) -> Result<CameraSource, String> + Send + Sync>;

impl Active {
    /// Our answer to the far end's `offer`, on the transports we already
    /// have.
    fn answer_to(&self, offer: &str) -> Result<String, String> {
        let video = self.video.as_ref().map(|v| sdp::LocalMedia {
            port: v.port,
            ufrag: &v.ice.ufrag,
            pwd: &v.ice.pwd,
            crypto_line: &v.crypto_line,
            candidates: &v.candidates,
            ssrc: Some(v.ssrc),
        });
        sdp::generate_sdp_answer_to(
            offer,
            &sdp::AnswerParams {
                local_ip: &self.local_ip,
                audio: sdp::LocalMedia {
                    port: self.audio_port,
                    ufrag: &self.local_ice.ufrag,
                    pwd: &self.local_ice.pwd,
                    crypto_line: &self.audio_crypto,
                    candidates: &self.audio_candidates,
                    ssrc: self.audio_ssrc,
                },
                video,
            },
        )
        .map_err(|e| e.to_string())
    }
}

/// Calls ringing here, kept until answered, declined, stopped or
/// [`RING_TIMEOUT`] old. Bounded, so a flood of invites can't grow it.
#[derive(Default)]
pub(crate) struct Offers {
    entries: VecDeque<RingingCall>,
    /// Calls that stopped ringing, so an answer already under way can
    /// tell the caller hung up meanwhile.
    stopped: VecDeque<(String, Instant)>,
}

struct RingingCall {
    call_id: String,
    offer: Option<IncomingOffer>,
    rang: bool,
    since: Instant,
}

impl Offers {
    fn entry(&mut self, call_id: &str, now: Instant) -> &mut RingingCall {
        self.expire(now);
        let index = match self.entries.iter().position(|e| e.call_id == call_id) {
            Some(index) => index,
            None => {
                if self.entries.len() >= OFFERS_KEPT {
                    self.entries.pop_front();
                }
                self.entries.push_back(RingingCall {
                    call_id: call_id.to_string(),
                    offer: None,
                    rang: false,
                    since: now,
                });
                self.entries.len() - 1
            }
        };
        &mut self.entries[index]
    }

    /// The app was told this call rings.
    pub(crate) fn rang(&mut self, call_id: &str, now: Instant) {
        self.entry(call_id, now).rang = true;
    }

    /// Keeps `offer`; true when the app hasn't been told it rings yet.
    pub(crate) fn keep(&mut self, offer: IncomingOffer, now: Instant) -> bool {
        let entry = self.entry(&offer.call_id, now);
        let unannounced = !entry.rang;
        entry.rang = true;
        entry.offer = Some(offer);
        unannounced
    }

    /// The offer, left in place until the answer is settled.
    pub(crate) fn peek(&mut self, call_id: &str, now: Instant) -> Option<IncomingOffer> {
        self.expire(now);
        self.entries
            .iter()
            .find(|e| e.call_id == call_id)?
            .offer
            .clone()
    }

    pub(crate) fn take(&mut self, call_id: &str, now: Instant) -> Option<IncomingOffer> {
        self.expire(now);
        let index = self.entries.iter().position(|e| e.call_id == call_id)?;
        self.entries.remove(index)?.offer
    }

    pub(crate) fn forget(&mut self, call_id: &str) {
        self.entries.retain(|e| e.call_id != call_id);
    }

    /// The call stopped ringing. Only a call the caller ended is
    /// remembered as stopped: "answered elsewhere" may be Teams telling
    /// this very endpoint that its own answer went through.
    pub(crate) fn stop(&mut self, call_id: &str, ended: bool, now: Instant) {
        self.forget(call_id);
        self.expire(now);
        if !ended {
            return;
        }
        if self.stopped.len() >= OFFERS_KEPT {
            self.stopped.pop_front();
        }
        self.stopped.push_back((call_id.to_string(), now));
    }

    pub(crate) fn was_stopped(&mut self, call_id: &str, now: Instant) -> bool {
        self.expire(now);
        self.stopped.iter().any(|(id, _)| id == call_id)
    }

    fn expire(&mut self, now: Instant) {
        self.entries
            .retain(|e| now.saturating_duration_since(e.since) < RING_TIMEOUT);
        self.stopped
            .retain(|(_, at)| now.saturating_duration_since(*at) < RING_TIMEOUT);
    }
}

/// The links that tell Teams a call is over.
struct Farewell {
    end: Option<Url>,
    reject: Option<Url>,
}

/// An offer Teams sent before we accepted, answered with an SDP answer.
struct InlineOffer {
    sdp: String,
    media_answer: Option<Url>,
    acceptance: Option<Url>,
    video: bool,
    end: Option<Url>,
    reject: Option<Url>,
}

/// How a ringing call gets answered.
enum Route {
    /// ost's shape: the offer came with the invite (or with `attach`).
    Inline(InlineOffer),
    /// The web client's shape: we accept with our own offer and the
    /// caller's media follows as a [`CallSignal::Negotiation`].
    Attached(AttachedCall),
}

/// Our sockets, candidates and credentials, before either side's SDP.
struct Gathered {
    socket: UdpSocket,
    port: u16,
    ip: String,
    candidates: Vec<IceCandidate>,
    ice: IceCredentials,
    video: Option<GatheredVideo>,
    audio_ssrc: Option<u32>,
}

struct GatheredVideo {
    socket: UdpSocket,
    port: u16,
    candidates: Vec<IceCandidate>,
    ice: IceCredentials,
    ssrc: u32,
}

/// The crypto lines a call's keys come from.
struct CryptoLines {
    audio: String,
    video: Option<String>,
}

impl Gathered {
    /// An offer on these transports, with the crypto lines it carries.
    fn offer(&self) -> (String, CryptoLines) {
        match &self.video {
            Some(video) => {
                let offer = sdp::generate_av_sdp_offer(&sdp::AvSdpParams {
                    local_ip: &self.ip,
                    audio_port: self.port,
                    video_port: video.port,
                    audio_ufrag: &self.ice.ufrag,
                    audio_pwd: &self.ice.pwd,
                    video_ufrag: &video.ice.ufrag,
                    video_pwd: &video.ice.pwd,
                    audio_candidates: &self.candidates,
                    video_candidates: &video.candidates,
                    video_ssrc_base: video.ssrc,
                    audio_ssrc: self.audio_ssrc.unwrap_or_else(random_ssrc),
                });
                (
                    offer.sdp,
                    CryptoLines {
                        audio: offer.audio_crypto_line,
                        video: Some(offer.video_crypto_line),
                    },
                )
            }
            None => {
                let offer = sdp::generate_sdp_offer(
                    &self.ip,
                    self.port,
                    &self.ice.ufrag,
                    &self.ice.pwd,
                    &self.candidates,
                );
                (
                    offer.sdp,
                    CryptoLines {
                        audio: offer.crypto_line,
                        video: None,
                    },
                )
            }
        }
    }

    /// Fresh crypto lines for answering an offer.
    fn answer_crypto(&self) -> CryptoLines {
        CryptoLines {
            audio: sdp::generate_crypto_line(),
            video: self.video.as_ref().map(|_| sdp::generate_crypto_line()),
        }
    }

    fn into_active(
        self,
        id: CallId,
        with: String,
        tone: bool,
        stage: Stage,
        direction: Direction,
        crypto: CryptoLines,
    ) -> Result<Active, ChatError> {
        let local_key = srtp::parse_crypto_line(&crypto.audio)
            .map_err(|e| other(format!("bad local SRTP key: {e}")))?;
        let clock = match VideoClock::new() {
            Ok(clock) => Some(Arc::new(clock)),
            Err(error) => {
                tracing::warn!(%error, "call: no video clock, audio only");
                None
            }
        };
        let video = match (self.video, crypto.video, clock) {
            (Some(video), Some(line), Some(clock)) => {
                let key = srtp::parse_crypto_line(&line)
                    .map_err(|e| other(format!("bad local video SRTP key: {e}")))?;
                Some(LocalVideo {
                    socket: Arc::new(video.socket),
                    port: video.port,
                    ice: video.ice,
                    key,
                    crypto_line: line,
                    candidates: video.candidates,
                    seen: Arc::default(),
                    picture: LatestPicture::default(),
                    ssrc: video.ssrc,
                    camera: VideoSwitch::default(),
                    self_view: LatestPicture::default(),
                    clock,
                    camera_generation: 0,
                    camera_wanted: false,
                })
            }
            _ => None,
        };
        Ok(Active {
            id,
            with,
            tone,
            stage,
            socket: Arc::new(self.socket),
            local_key,
            local_ice: self.ice,
            local_ip: self.ip,
            audio_port: self.port,
            audio_crypto: crypto.audio,
            audio_candidates: self.candidates,
            direction,
            end: None,
            reject: None,
            remote: None,
            media: None,
            muted: false,
            microphone: MicSlot::default(),
            echo: EchoReference::default(),
            heard: Arc::new(AtomicU64::new(0)),
            video,
            video_up: false,
            audio_ssrc: self.audio_ssrc,
        })
    }
}

/// Opens the media sockets and finds our candidates: host, and the public
/// address when Teams' TURN service answers STUN.
async fn gather(calls: &TeamsCalls, with_video: bool) -> Result<Gathered, ChatError> {
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| other(format!("cannot open a media socket: {e}")))?;
    let local_addr = socket
        .local_addr()
        .map_err(|e| other(format!("media socket has no address: {e}")))?;
    let mut candidates = ice::gather_host_candidates(local_addr);

    let relay = calls.relay_credentials().await;
    match &relay {
        Ok(_) => tracing::debug!("call: relay credentials ok"),
        Err(e) => tracing::warn!(error = %kind(e), "call: relay credentials failed"),
    }
    if let Ok(relay) = &relay {
        if let Some(stun) = stun_server(relay).await {
            match ice::gather_srflx_candidate(&socket, stun).await {
                Some(candidate) => {
                    tracing::debug!("call: public address found");
                    candidates.push(candidate);
                }
                None => tracing::debug!("call: no public address from STUN"),
            }
        }
        probe_relay(relay.clone());
    }

    let ice = IceCredentials {
        ufrag: sdp::generate_ice_ufrag(),
        pwd: sdp::generate_ice_pwd(),
    };
    let ip = candidates
        .first()
        .map_or_else(sdp::get_local_ip, |c| c.address.clone());
    let video = if with_video {
        let (socket, candidates) = open_video_socket().await?;
        let port = socket
            .local_addr()
            .map_err(|e| other(format!("video socket has no address: {e}")))?
            .port();
        Some(GatheredVideo {
            socket,
            port,
            candidates,
            ice: IceCredentials {
                ufrag: sdp::generate_ice_ufrag(),
                pwd: sdp::generate_ice_pwd(),
            },
            ssrc: random_ssrc(),
        })
    } else {
        None
    };
    let audio_ssrc = video.as_ref().map(|_| random_ssrc());
    Ok(Gathered {
        socket,
        port: local_addr.port(),
        ip,
        candidates,
        ice,
        video,
        audio_ssrc,
    })
}

pub(crate) struct CallControl {
    active: Mutex<Option<Active>>,
    events: Mutex<Option<mpsc::Sender<Event>>>,
    calls: Mutex<Option<Arc<TeamsCalls>>>,
    offers: Mutex<Offers>,
    open_camera: CameraOpener,
}

impl Default for CallControl {
    fn default() -> Self {
        Self::with_camera(Arc::new(|clock, preview| {
            CameraSource::open_default(clock, Some(preview)).map_err(|e| e.to_string())
        }))
    }
}

/// How a request to turn the camera on or off ended under the lock.
enum CameraStep {
    Done(Option<CameraSource>),
    Open {
        generation: u64,
        clock: Arc<VideoClock>,
        self_view: LatestPicture,
    },
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What went wrong, without URLs, bodies or anything else from the wire,
/// so it can go into a log that ends up in a public issue.
fn kind(error: &CoreError) -> String {
    match error {
        CoreError::Http { status, .. } => format!("HTTP {status}"),
        CoreError::Request(e) if e.is_timeout() => "request timed out".into(),
        CoreError::Request(e) if e.is_connect() => "could not connect".into(),
        CoreError::Request(_) => "request failed".into(),
        CoreError::Decode { .. } => "unexpected response".into(),
        CoreError::MissingField { field, .. } => format!("response missing {field}"),
        CoreError::UntrustedLink => "link outside Microsoft hosts".into(),
        CoreError::SessionExpired(_) => "session expired".into(),
        other => format!("{:?}", std::mem::discriminant(other)),
    }
}

fn other(message: impl Into<String>) -> ChatError {
    ChatError::Other(message.into())
}

impl CallControl {
    fn with_camera(open_camera: CameraOpener) -> Self {
        Self {
            active: Mutex::default(),
            events: Mutex::default(),
            calls: Mutex::default(),
            offers: Mutex::default(),
            open_camera,
        }
    }

    pub(crate) fn set_events(&self, events: mpsc::Sender<Event>) {
        *lock(&self.events) = Some(events);
    }

    async fn emit(&self, event: Event) {
        let events = lock(&self.events).clone();
        if let Some(events) = events {
            events.send(event).await.ok();
        }
    }

    fn teams_calls(&self, client: &Arc<TeamsClient>) -> Result<Arc<TeamsCalls>, ChatError> {
        let mut calls = lock(&self.calls);
        if let Some(calls) = calls.as_ref() {
            return Ok(calls.clone());
        }
        let created = Arc::new(TeamsCalls::new(client.clone())?);
        *calls = Some(created.clone());
        Ok(created)
    }

    /// Places a call to `callee`; [`Event::CallConnected`] follows when it
    /// is accepted and media flows.
    pub(crate) async fn place(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        session: Option<PushSession>,
        callee: Callee,
        with: String,
    ) -> Result<CallId, ChatError> {
        let session = session
            .ok_or_else(|| other("not connected to Teams push yet; try again in a moment"))?;
        if lock(&self.active).is_some() {
            return Err(other("a call is already running"));
        }
        let calls = self.teams_calls(client)?;
        let tone = matches!(callee, Callee::EchoBot);
        let gathered = gather(&calls, offer_video() && !tone).await?;
        let (offer_sdp, crypto) = gathered.offer();
        let id = CallId(random_uuid());
        let active = gathered.into_active(
            id.clone(),
            with,
            tone,
            Stage::Ringing,
            Direction::Placed,
            crypto,
        )?;
        self.install(active)?;
        let caller = calls.caller();
        tracing::debug!(
            sound_test = tone,
            video = offer_video() && !tone,
            "call: placing"
        );
        if let Err(e) = calls
            .place_call(&caller, &session, &callee, &offer_sdp)
            .await
        {
            tracing::warn!(error = %kind(&e), "call: placing failed");
            self.discard(&id);
            return Err(e.into());
        }
        tracing::debug!("call: placed; waiting for the far end");
        self.end_if_unanswered(client, id.clone());
        Ok(id)
    }

    fn install(&self, call: Active) -> Result<(), ChatError> {
        let mut active = lock(&self.active);
        if active.is_some() {
            return Err(other("a call is already running"));
        }
        *active = Some(call);
        Ok(())
    }

    /// Drops the active call without telling the app, for a call the app
    /// already knows failed.
    fn discard(&self, id: &CallId) {
        let mut active = lock(&self.active);
        if active.as_ref().is_some_and(|a| &a.id == id) {
            active.take();
        }
    }

    /// The app was told `call_id` rings.
    pub(crate) fn rang(&self, call_id: &str) {
        lock(&self.offers).rang(call_id, Instant::now());
    }

    /// Keeps how to answer a ringing call. Returns the ring for the app
    /// when the invite didn't already raise one.
    pub(crate) fn keep_offer(&self, offer: IncomingOffer) -> Option<Event> {
        let call = CallId(offer.call_id.clone());
        let group = offer.group;
        let caller = offer.caller_name.clone().unwrap_or_default();
        tracing::debug!(?offer, "call: ringing call kept");
        lock(&self.offers)
            .keep(offer, Instant::now())
            .then_some(Event::IncomingCall {
                call,
                caller,
                group,
            })
    }

    /// A call stopped ringing here. If it ended while Snak was answering
    /// it, that call is over too.
    pub(crate) async fn on_call_stopped(&self, call_id: &str, reason: CallStopReason) {
        lock(&self.offers).stop(call_id, reason == CallStopReason::Ended, Instant::now());
        let ours = lock(&self.active)
            .as_ref()
            .is_some_and(|a| a.id.0 == call_id);
        if ours && reason == CallStopReason::Ended {
            tracing::debug!("call: ended by the caller");
            self.finish(&CallId(call_id.to_string())).await;
        }
    }

    fn stopped_meanwhile(&self, id: &CallId) -> bool {
        lock(&self.offers).was_stopped(&id.0, Instant::now())
    }

    /// Answers a ringing call; [`Event::CallConnected`] follows once media
    /// flows. When answering fails, the call is turned down so the caller
    /// isn't left waiting on a leg nobody drives.
    pub(crate) async fn answer(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        session: Option<PushSession>,
        call: &CallId,
    ) -> Result<(), ChatError> {
        let session = session
            .ok_or_else(|| other("not connected to Teams push yet; try again in a moment"))?;
        if lock(&self.active).is_some() {
            return Err(other("a call is already running"));
        }
        let offer = lock(&self.offers)
            .peek(&call.0, Instant::now())
            .ok_or_else(|| other("this call stopped ringing"))?;
        if offer.group {
            return Err(other(
                "Snak answers one-on-one calls only; answer this one in Teams",
            ));
        }
        let calls = self.teams_calls(client)?;
        let mut reject = offer.links.reject.clone();
        let result = self
            .answer_offer(client, &session, call, &calls, &offer, &mut reject)
            .await;
        lock(&self.offers).forget(&call.0);
        if result.is_err() && !self.stopped_meanwhile(call) {
            match reject {
                Some(reject) => match calls.reject(&reject).await {
                    Ok(()) => tracing::debug!("call: turned down after answering failed"),
                    Err(e) => {
                        tracing::warn!(error = %kind(&e), "call: turning down failed too");
                    }
                },
                None => tracing::debug!("call: no reject link; the caller waits it out"),
            }
        }
        result
    }

    async fn answer_offer(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        session: &PushSession,
        call: &CallId,
        calls: &TeamsCalls,
        offer: &IncomingOffer,
        reject: &mut Option<Url>,
    ) -> Result<(), ChatError> {
        let route = match offer.sdp_offer.clone() {
            Some(sdp) => Route::Inline(InlineOffer {
                sdp,
                media_answer: offer.links.media_answer.clone(),
                acceptance: offer.links.acceptance.clone(),
                video: offer.video,
                end: offer.links.end.clone(),
                reject: offer.links.reject.clone(),
            }),
            None => {
                let attached = calls
                    .attach(&calls.caller(), session, offer)
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %kind(&e), "call: attaching failed");
                        ChatError::from(e)
                    })?;
                if attached.reject.is_some() {
                    reject.clone_from(&attached.reject);
                }
                match attached.sdp_offer.clone() {
                    Some(sdp) => Route::Inline(InlineOffer {
                        sdp,
                        media_answer: attached.media_answer.clone(),
                        acceptance: attached.acceptance.clone(),
                        video: attached.video || offer.video,
                        end: None,
                        reject: reject.clone(),
                    }),
                    None => Route::Attached(attached),
                }
            }
        };
        match route {
            Route::Inline(inline) => self.answer_inline(client, call, calls, inline).await,
            Route::Attached(attached) => {
                self.accept_attached(client, session, call, calls, &attached, offer.video)
                    .await
            }
        }
    }

    /// Fails when the caller hung up after the call was installed.
    fn check_still_ringing(&self, id: &CallId) -> Result<(), ChatError> {
        if self.stopped_meanwhile(id) {
            self.discard(id);
            return Err(other("the caller hung up"));
        }
        Ok(())
    }

    async fn answer_inline(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        id: &CallId,
        calls: &TeamsCalls,
        offer: InlineOffer,
    ) -> Result<(), ChatError> {
        let video_offered = offer.video
            && sdp::parse_sdp_offer(&offer.sdp)
                .ok()
                .and_then(|info| info.video?.h264)
                .is_some();
        let gathered = gather(calls, offer_video() && video_offered).await?;
        let crypto = gathered.answer_crypto();
        let mut active = gathered.into_active(
            id.clone(),
            String::new(),
            false,
            Stage::Connecting,
            Direction::Answered,
            crypto,
        )?;
        active.end = offer.end.clone();
        active.reject = offer.reject.clone();
        let answer = active
            .answer_to(&offer.sdp)
            .map_err(|e| other(format!("cannot answer this call: {e}")))?;
        let video = sdp::accepts_video(&answer);
        self.install(active)?;
        self.check_still_ringing(id)?;
        tracing::debug!(video, "call: answering an inline offer");
        if let Err(e) = calls
            .answer(
                offer.media_answer.as_ref(),
                offer.acceptance.as_ref(),
                &answer,
                video,
            )
            .await
        {
            tracing::warn!(error = %kind(&e), "call: answering failed");
            self.discard(id);
            return Err(e.into());
        }
        self.check_still_ringing(id)?;
        let control = self.clone();
        let client = client.clone();
        let id = id.clone();
        tokio::spawn(async move {
            control.connect_or_hang_up(&client, &id, offer.sdp).await;
        });
        Ok(())
    }

    async fn accept_attached(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        session: &PushSession,
        id: &CallId,
        calls: &TeamsCalls,
        attached: &AttachedCall,
        video_offered: bool,
    ) -> Result<(), ChatError> {
        let gathered = gather(calls, offer_video() && (attached.video || video_offered)).await?;
        let (offer_sdp, crypto) = gathered.offer();
        let mut active = gathered.into_active(
            id.clone(),
            String::new(),
            false,
            Stage::Ringing,
            Direction::Answered,
            crypto,
        )?;
        active.reject = attached.reject.clone();
        let video = active.video.is_some();
        self.install(active)?;
        self.check_still_ringing(id)?;
        tracing::debug!(video, "call: accepting with our offer");
        match calls
            .accept_with_offer(&calls.caller(), session, attached, &offer_sdp, video)
            .await
        {
            Ok(leg) => {
                if let Some(active) = lock(&self.active).as_mut().filter(|a| &a.id == id) {
                    active.end = leg.end_url();
                }
            }
            Err(e) => {
                tracing::warn!(error = %kind(&e), "call: accepting failed");
                self.discard(id);
                return Err(e.into());
            }
        }
        if self.stopped_meanwhile(id) {
            self.hang_up(client, id).await.ok();
            return Err(other("the caller hung up"));
        }
        self.end_if_unanswered(client, id.clone());
        Ok(())
    }

    /// Turns a ringing call down. Without a `reject` link, or when Teams
    /// refuses the rejection, it only stops ringing here.
    pub(crate) async fn decline(
        &self,
        client: &Arc<TeamsClient>,
        call: &CallId,
    ) -> Result<(), ChatError> {
        let offer = lock(&self.offers).take(&call.0, Instant::now());
        let Some(reject) = offer.and_then(|o| o.links.reject) else {
            tracing::debug!("call: no reject link; declined here only");
            return Ok(());
        };
        let calls = self.teams_calls(client)?;
        match calls.reject(&reject).await {
            Ok(()) => tracing::debug!("call: declined"),
            Err(e) => {
                tracing::warn!(error = %kind(&e), "call: declining failed; declined here only");
            }
        }
        Ok(())
    }

    /// Hangs up, telling Teams, when the far end never picks up or never
    /// sends its media.
    fn end_if_unanswered(self: &Arc<Self>, client: &Arc<TeamsClient>, id: CallId) {
        let control = self.clone();
        let client = client.clone();
        tokio::spawn(async move {
            tokio::time::sleep(ANSWER_TIMEOUT).await;
            let still_ringing = lock(&control.active)
                .as_ref()
                .is_some_and(|a| a.id == id && a.stage == Stage::Ringing);
            if still_ringing {
                tracing::warn!("call: the far end never connected; giving up");
                control.hang_up(&client, &id).await.ok();
            }
        });
    }

    /// A push for one of our callback paths.
    pub(crate) async fn on_signal(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        session: Option<PushSession>,
        signal: CallSignal,
    ) {
        let (stage, next, id) = {
            let mut active = lock(&self.active);
            let call = active.as_ref().map(|a| (a.stage, a.direction));
            let next = step(call, &signal);
            if next == Step::Connect
                && let Some(active) = active.as_mut()
            {
                active.stage = Stage::Connecting;
            }
            (
                call.map(|(stage, _)| stage),
                next,
                active.as_ref().map(|a| a.id.clone()),
            )
        };
        let Some(id) = id else {
            tracing::debug!("call: signal without a call");
            return;
        };
        match (next, signal) {
            (_, CallSignal::Other(keys)) => {
                tracing::debug!(?keys, "call: signal not acted on");
            }
            (Step::Ignore, _) => tracing::debug!(?stage, "call: signal ignored"),
            (Step::Connect, CallSignal::Accepted(acceptance)) => {
                tracing::debug!("call: accepted");
                if let Some(active) = lock(&self.active).as_mut().filter(|a| a.id == id) {
                    active.end = acceptance.end_url();
                }
                if let Some(session) = &session
                    && let Err(e) = self.confirm(client, session, &acceptance).await
                {
                    tracing::warn!(error = %e, "call: connecting failed");
                    self.hang_up(client, &id).await.ok();
                    return;
                }
                let Some(answer) = acceptance.sdp_answer.clone() else {
                    tracing::warn!("call: connecting failed: acceptance carried no SDP answer");
                    self.hang_up(client, &id).await.ok();
                    return;
                };
                self.connect_or_hang_up(client, &id, answer).await;
            }
            (step @ (Step::Connect | Step::Renegotiate), CallSignal::Negotiation(negotiation)) => {
                tracing::debug!(?step, "call: the far end sent its media");
                if step == Step::Renegotiate {
                    self.compare_with_session(&id, &negotiation.sdp_offer);
                }
                let answered = self
                    .answer_negotiation(client, session.as_ref(), &id, &negotiation)
                    .await;
                match (step, answered) {
                    (Step::Connect, Ok(())) => {
                        self.connect_or_hang_up(client, &id, negotiation.sdp_offer)
                            .await;
                    }
                    (Step::Connect, Err(e)) => {
                        tracing::warn!(error = %e, "call: connecting failed");
                        self.hang_up(client, &id).await.ok();
                    }
                    (_, Err(e)) => tracing::warn!(error = %e, "call: renegotiation not answered"),
                    (_, Ok(())) => {}
                }
            }
            (_, CallSignal::Rejected(end) | CallSignal::Ended(end)) => {
                tracing::debug!(
                    code = end.code,
                    sub_code = end.sub_code,
                    "call: ended by Teams"
                );
                self.finish(&id).await;
            }
            (step, _) => tracing::debug!(?step, "call: signal does not fit the call"),
        }
    }

    /// Warns when a renegotiation moves the far end's media away from what
    /// the running session uses; the session keeps going on the old values.
    fn compare_with_session(&self, id: &CallId, offer: &str) {
        let Ok(newer) = RemoteMedia::from_sdp(offer) else {
            tracing::debug!("call: renegotiation without usable audio");
            return;
        };
        let active = lock(&self.active);
        let Some(running) = active
            .as_ref()
            .filter(|a| &a.id == id)
            .and_then(|a| a.remote.as_ref())
        else {
            return;
        };
        let changes = running.changes(&RemoteSummary::of(&newer));
        if !changes.is_empty() {
            tracing::warn!(
                ?changes,
                "call: the far end's media changed; the session keeps the old one"
            );
        }
    }

    async fn confirm(
        &self,
        client: &Arc<TeamsClient>,
        session: &PushSession,
        acceptance: &Acceptance,
    ) -> Result<(), String> {
        let calls = self.teams_calls(client).map_err(|e| e.to_string())?;
        calls
            .confirm(session, acceptance)
            .await
            .map_err(|e| format!("confirming failed: {}", kind(&e)))?;
        tracing::debug!("call: acceptance confirmed");
        Ok(())
    }

    /// Answers the far end's media with ours, unchanged.
    async fn answer_negotiation(
        &self,
        client: &Arc<TeamsClient>,
        session: Option<&PushSession>,
        id: &CallId,
        negotiation: &Negotiation,
    ) -> Result<(), String> {
        let answer = {
            let active = lock(&self.active);
            let active = active
                .as_ref()
                .filter(|a| &a.id == id)
                .ok_or("call went away")?;
            active.answer_to(&negotiation.sdp_offer)?
        };
        let video = sdp::accepts_video(&answer);
        let link = negotiation
            .media_answer
            .as_ref()
            .ok_or("the far end's media came without a mediaAnswer link")?;
        let session = session.ok_or("not connected to Teams push")?;
        let calls = self.teams_calls(client).map_err(|e| e.to_string())?;
        calls
            .answer_negotiation(&calls.caller(), session, link, &answer, video)
            .await
            .map_err(|e| format!("answering the far end's media failed: {}", kind(&e)))?;
        tracing::debug!("call: answered the far end's media");
        Ok(())
    }

    async fn connect_or_hang_up(&self, client: &Arc<TeamsClient>, id: &CallId, remote_sdp: String) {
        if let Err(e) = self.connect(id, &remote_sdp).await {
            tracing::warn!(error = %e, "call: connecting failed");
            self.hang_up(client, id).await.ok();
        }
    }

    /// Runs ICE against the far end's `remote_sdp` and starts media.
    async fn connect(&self, id: &CallId, remote_sdp: &str) -> Result<(), String> {
        let remote = RemoteMedia::from_sdp(remote_sdp)?;
        let (socket, local_ice, local_key, direction) = {
            let mut active = lock(&self.active);
            let active = active
                .as_mut()
                .filter(|a| &a.id == id)
                .ok_or("call went away")?;
            active.stage = Stage::Connecting;
            active.remote = Some(RemoteSummary::of(&remote));
            (
                active.socket.clone(),
                active.local_ice.clone(),
                active.local_key.clone(),
                active.direction,
            )
        };
        let id = id.clone();
        let controlling = direction == Direction::Placed || remote.ice_lite;
        tracing::debug!(
            candidates = remote.candidates.len(),
            controlling,
            "call: far end's media read"
        );

        let agent = IceAgent::new(local_ice.clone(), remote.ice.clone(), controlling)
            .map_err(|e| e.to_string())?;
        let path = agent
            .check_connectivity(&socket, &remote.candidates)
            .await
            .map_err(|_| "ICE failed: no candidate pair answered".to_string())?;
        let controlling = agent.is_controlling();
        tracing::debug!(controlling, "call: ICE connected");

        let ice_for_media =
            IceAgent::new(local_ice, remote.ice, controlling).map_err(|e| e.to_string())?;
        let (tone, heard, muted, microphone, echo, local_video, audio_ssrc) = {
            let active = lock(&self.active);
            let active = active
                .as_ref()
                .filter(|a| a.id == id)
                .ok_or("call went away")?;
            let local_video = active.video.as_ref().map(|v| LocalVideoParts {
                socket: v.socket.clone(),
                ice: v.ice.clone(),
                key: v.key.clone(),
                seen: v.seen.clone(),
                picture: v.picture.clone(),
                ssrc: v.ssrc,
                camera: v.camera.source(),
            });
            (
                active.tone,
                active.heard.clone(),
                active.muted,
                active.microphone.clone(),
                active.echo.clone(),
                local_video,
                active.audio_ssrc,
            )
        };
        let video = match local_video {
            Some(local) => connect_video(local, remote_sdp, controlling).await,
            None => None,
        };
        let video_up = video.is_some();
        let speaker_echo = echo.clone();
        let speaker = tokio::task::spawn_blocking(move || Speaker::open(speaker_echo))
            .await
            .map_err(|e| e.to_string())?
            .inspect_err(|error| tracing::debug!(%error, "call: no speaker"))
            .ok();
        if wants_microphone(Stage::Connecting, muted) {
            open_microphone(&microphone, &echo);
        }
        let fallback: Box<dyn AudioSource> = if tone {
            Box::new(ToneSource::new(SOUND_TEST_TONE_HZ))
        } else {
            Box::new(SilenceSource)
        };
        let source = CallSource {
            microphone,
            fallback,
        };
        let media = MediaSession::start(
            SessionConfig {
                socket,
                remote_addr: path.remote_addr,
                local_key,
                remote_key: remote.key,
                ice: Some(ice_for_media),
                video,
                ssrc: audio_ssrc,
            },
            Box::new(source),
            Box::new(CallSink {
                level: LevelSink { heard },
                speaker,
            }),
        )
        .map_err(|e| format!("media failed to start: {e}"))?;
        media.set_muted(muted);
        tracing::debug!("call: media started");

        let with = {
            let mut active = lock(&self.active);
            let Some(active) = active.as_mut().filter(|a| a.id == id) else {
                return Err("call went away".into());
            };
            active.video_up = video_up;
            active.install_media(media);
            active.with.clone()
        };
        self.emit(Event::CallConnected { call: id, with }).await;
        Ok(())
    }

    /// Stops media, logs how the call went, and tells the app it's over.
    /// Returns where Teams can be told.
    async fn finish(&self, id: &CallId) -> Option<Farewell> {
        let active = {
            let mut active = lock(&self.active);
            if !active.as_ref().is_some_and(|a| &a.id == id) {
                return None;
            }
            active.take()?
        };
        let heard = active.heard.load(Ordering::Relaxed);
        if let Some(media) = active.media {
            let stats = media.stop().await;
            tracing::info!(
                sent = stats.packets_sent,
                received = stats.packets_received,
                rejected = stats.rejected,
                ignored = stats.ignored,
                heard,
                "call: media stopped"
            );
            if let Some(video) = &active.video {
                if let Some(camera) = video.camera.replace(None) {
                    log_camera(&camera);
                }
                tracing::info!(
                    packets = stats.video_packets_received,
                    frames = video.seen.frames.load(Ordering::Relaxed),
                    keyframes = video.seen.keyframes.load(Ordering::Relaxed),
                    dropped = stats.video_frames_dropped,
                    pli = stats.pli_sent,
                    "call: video received"
                );
            }
        }
        self.emit(Event::CallEnded(id.clone())).await;
        Some(Farewell {
            end: active.end,
            reject: active.reject,
        })
    }

    /// Ends the call here and tells Teams: through the `end` link, or by
    /// turning the leg down when there is none.
    pub(crate) async fn hang_up(
        &self,
        client: &Arc<TeamsClient>,
        id: &CallId,
    ) -> Result<(), ChatError> {
        let Some(farewell) = self.finish(id).await else {
            return Ok(());
        };
        let calls = self.teams_calls(client)?;
        let result = match (farewell.end, farewell.reject) {
            (Some(end), _) => calls.hang_up(&end).await,
            (None, Some(reject)) => {
                tracing::debug!("call: no end link; turning the leg down instead");
                calls.reject(&reject).await
            }
            (None, None) => {
                tracing::warn!("call: no end or reject link; dropped here only");
                return Ok(());
            }
        };
        result.map_err(|e| {
            tracing::warn!(error = %kind(&e), "call: hang up failed");
            ChatError::from(e)
        })
    }

    pub(crate) fn set_muted(&self, id: &CallId, muted: bool) -> Result<(), ChatError> {
        let mut active = lock(&self.active);
        let active = active
            .as_mut()
            .filter(|a| &a.id == id)
            .ok_or_else(|| other("no such call"))?;
        active.muted = muted;
        if let Some(media) = &active.media {
            media.set_muted(muted);
        }
        if wants_microphone(active.stage, muted) {
            open_microphone(&active.microphone, &active.echo);
        }
        Ok(())
    }

    /// Opens the camera into the call's video, or closes it. Only a call
    /// whose answer took video can carry it: adding video to a call that
    /// started without would need a new offer and answer (renegotiation),
    /// which Snak doesn't do.
    pub(crate) async fn set_camera(&self, id: &CallId, on: bool) -> Result<(), ChatError> {
        let step = {
            let mut active = lock(&self.active);
            let active = active
                .as_mut()
                .filter(|a| &a.id == id)
                .ok_or_else(|| other("no such call"))?;
            let (video_up, stage) = (active.video_up, active.stage);
            let Some(video) = active.video.as_mut() else {
                return Err(other(if offer_video() {
                    "this call was set up without video, so the camera can't join it"
                } else {
                    "video in calls is off: start Snak with SNAK_CALL_VIDEO=1 to use the camera in calls"
                }));
            };
            if !video_up {
                return Err(other(if stage == Stage::Connected {
                    "the other side didn't take video in this call, so the camera can't join it"
                } else {
                    "the camera can be turned on once the call connects"
                }));
            }
            video.camera_generation += 1;
            video.camera_wanted = on;
            let running = video.camera.inspect(|c| !c.failed()).unwrap_or(false);
            if on && running {
                CameraStep::Done(None)
            } else if on {
                let gone = video.camera.replace(None);
                video.self_view.clear();
                if let Some(gone) = gone {
                    log_camera(&gone);
                }
                CameraStep::Open {
                    generation: video.camera_generation,
                    clock: video.clock.clone(),
                    self_view: video.self_view.clone(),
                }
            } else {
                let gone = video.camera.replace(None);
                video.self_view.clear();
                CameraStep::Done(gone)
            }
        };
        let (generation, clock, self_view) = match step {
            CameraStep::Done(gone) => {
                if let Some(gone) = gone {
                    log_camera(&gone);
                }
                return Ok(());
            }
            CameraStep::Open {
                generation,
                clock,
                self_view,
            } => (generation, clock, self_view),
        };
        let open = self.open_camera.clone();
        let opened = tokio::task::spawn_blocking(move || open(clock, self_view))
            .await
            .map_err(|_| other("camera thread failed"))?;
        let mut ended = false;
        let mut current = false;
        let leftover = {
            let mut active = lock(&self.active);
            let video = active
                .as_mut()
                .filter(|a| &a.id == id)
                .and_then(|a| a.video.as_mut());
            match (video, opened) {
                (None, opened) => {
                    ended = true;
                    opened.ok()
                }
                (Some(video), opened)
                    if video.camera_generation != generation || !video.camera_wanted =>
                {
                    opened.ok()
                }
                (Some(_), Err(e)) => {
                    tracing::warn!("call: camera did not open");
                    return Err(other(e));
                }
                (Some(video), Ok(camera)) => {
                    current = true;
                    video.self_view.clear();
                    video.camera.replace(Some(camera))
                }
            }
        };
        drop(leftover);
        if ended {
            return Err(other("the call ended"));
        }
        if current {
            tracing::info!("call: camera on");
        }
        Ok(())
    }

    /// The camera is meant to be on but stopped delivering, so the app can
    /// show it off and close it.
    pub(crate) fn camera_stopped(&self, id: &CallId) -> bool {
        let active = lock(&self.active);
        active
            .as_ref()
            .filter(|a| &a.id == id)
            .and_then(|a| a.video.as_ref())
            .and_then(|v| v.camera.inspect(CameraSource::failed))
            .unwrap_or(false)
    }

    /// What the user's own camera sends, while it is on and delivering.
    pub(crate) fn local_picture(&self, id: &CallId) -> Option<Picture> {
        let active = lock(&self.active);
        let video = active.as_ref().filter(|a| &a.id == id)?.video.as_ref()?;
        if !video.camera.inspect(|c| !c.failed()).unwrap_or(false) {
            return None;
        }
        video.self_view.get()
    }

    pub(crate) fn remote_picture(&self, id: &CallId) -> Option<Picture> {
        lock(&self.active)
            .as_ref()
            .filter(|a| &a.id == id)?
            .video
            .as_ref()?
            .picture
            .get()
    }

    pub(crate) fn sound_test_name() -> String {
        SOUND_TEST.into()
    }
}

/// What the far end's SDP says about where and how to send.
struct RemoteMedia {
    ice: IceCredentials,
    key: SrtpKeyingMaterial,
    candidates: Vec<IceCandidate>,
    /// `a=ice-lite`: the far end never nominates, so we must.
    ice_lite: bool,
}

/// The far end's media as the running session uses it, to notice when a
/// renegotiation moves it.
#[derive(Clone, PartialEq, Eq)]
struct RemoteSummary {
    ice: (String, String),
    key: Vec<u8>,
    candidates: Vec<String>,
}

impl RemoteSummary {
    fn of(remote: &RemoteMedia) -> Self {
        let mut candidates: Vec<String> = remote
            .candidates
            .iter()
            .filter(|c| c.transport == ice::Transport::Udp)
            .map(|c| format!("{}:{}", c.address, c.port))
            .collect();
        candidates.sort();
        Self {
            ice: (remote.ice.ufrag.clone(), remote.ice.pwd.clone()),
            key: [remote.key.master_key.as_slice(), &remote.key.master_salt].concat(),
            candidates,
        }
    }

    /// What moved, by name only, since keys and addresses stay out of logs.
    fn changes(&self, newer: &Self) -> Vec<&'static str> {
        [
            (self.ice != newer.ice, "ICE credentials"),
            (self.key != newer.key, "SRTP key"),
            (self.candidates != newer.candidates, "candidates"),
        ]
        .into_iter()
        .filter_map(|(changed, name)| changed.then_some(name))
        .collect()
    }
}

impl RemoteMedia {
    fn from_sdp(answer: &str) -> Result<Self, String> {
        let info = sdp::parse_sdp_offer(answer).map_err(|e| format!("bad SDP answer: {e}"))?;
        let key = sdp::select_crypto(&info.crypto_lines)
            .and_then(|line| srtp::parse_crypto_line(line).ok())
            .ok_or("SDP answer has no usable a=crypto line (DTLS-only?)")?;
        let candidates = ice::parse_candidates_from_sdp_section(answer, "audio");
        let candidates = if candidates.is_empty() {
            ice::parse_candidates_from_sdp(answer)
        } else {
            candidates
        };
        if candidates.is_empty() {
            return Err("SDP answer has no ICE candidates".into());
        }
        Ok(Self {
            ice: IceCredentials {
                ufrag: info.ice_ufrag,
                pwd: info.ice_pwd,
            },
            key,
            candidates,
            ice_lite: answer.lines().any(|line| line.trim() == "a=ice-lite"),
        })
    }
}

fn log_camera(camera: &CameraSource) {
    let stats = camera.stats();
    tracing::info!(
        captured = stats.captured,
        replaced = stats.replaced,
        encoded = stats.encoded,
        unusable = stats.unusable,
        grab_errors = stats.grab_errors,
        failed = camera.failed(),
        "call: camera off"
    );
}

/// A second socket for the video m-line, with its host candidates.
async fn open_video_socket() -> Result<(UdpSocket, Vec<IceCandidate>), ChatError> {
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| other(format!("cannot open a video socket: {e}")))?;
    let addr = socket
        .local_addr()
        .map_err(|e| other(format!("video socket has no address: {e}")))?;
    Ok((socket, ice::gather_host_candidates(addr)))
}

fn random_ssrc() -> u32 {
    let uuid = random_uuid();
    u32::from_str_radix(uuid.get(..8).unwrap_or_default(), 16).unwrap_or(1)
}

/// What the far end's answer says about its video m-line.
struct RemoteVideo {
    ice: IceCredentials,
    key: SrtpKeyingMaterial,
    candidates: Vec<IceCandidate>,
    format: video::H264Format,
}

impl RemoteVideo {
    /// `None` when the answer declines video or leaves out something it needs.
    fn from_sdp(answer: &str) -> Option<Self> {
        let info = sdp::parse_sdp_offer(answer).ok()?.video?;
        let format = info.h264?;
        let key = sdp::select_crypto(&info.crypto_lines)
            .and_then(|line| srtp::parse_crypto_line(line).ok())?;
        let candidates = ice::parse_candidates_from_sdp_section(answer, "video");
        if candidates.is_empty() {
            return None;
        }
        Some(Self {
            ice: IceCredentials {
                ufrag: info.ice_ufrag,
                pwd: info.ice_pwd,
            },
            key,
            candidates,
            format,
        })
    }

    fn wrapping(&self) -> Wrapping {
        if self.format.microsoft_svc {
            Wrapping::MicrosoftSvc(svc_layout(EncoderSettings::CALL))
        } else {
            Wrapping::Plain
        }
    }
}

/// The stream layout an X-H264UC peer is told about, matching what the
/// camera's encoder sends.
fn svc_layout(settings: EncoderSettings) -> SvcConfig {
    let width = u16::try_from(settings.width).unwrap_or(u16::MAX);
    let height = u16::try_from(settings.height).unwrap_or(u16::MAX);
    SvcConfig {
        coded_width: width,
        coded_height: height,
        display_width: width,
        display_height: height,
        bitrate: settings.bitrate_bps,
        fps_idx: match settings.frame_rate {
            0..=9 => 0,
            10..=13 => 1,
            14..=20 => 2,
            21..=27 => 3,
            _ => 4,
        },
        constrained_baseline: true,
    }
}

/// What [`connect_video`] needs from our side of the video m-line.
struct LocalVideoParts {
    socket: Arc<UdpSocket>,
    ice: IceCredentials,
    key: SrtpKeyingMaterial,
    seen: Arc<VideoCounts>,
    picture: LatestPicture,
    ssrc: u32,
    camera: SwitchedSource<CameraSource>,
}

/// Runs ICE on the video socket and builds the video half of the session.
/// Any failure leaves the call audio-only rather than ending it.
async fn connect_video(
    local: LocalVideoParts,
    answer: &str,
    controlling: bool,
) -> Option<VideoConfig> {
    let LocalVideoParts {
        socket,
        ice: local_ice,
        key: local_key,
        seen,
        picture,
        ssrc,
        camera,
    } = local;
    let Some(remote) = RemoteVideo::from_sdp(answer) else {
        tracing::debug!("call: answer has no usable video");
        return None;
    };
    let agent = IceAgent::new(local_ice.clone(), remote.ice.clone(), controlling).ok()?;
    let Ok(path) = agent.check_connectivity(&socket, &remote.candidates).await else {
        tracing::warn!("call: video ICE failed; audio only");
        return None;
    };
    tracing::debug!(
        svc = remote.format.microsoft_svc,
        "call: video ICE connected"
    );
    let ice = IceAgent::new(local_ice, remote.ice.clone(), agent.is_controlling()).ok()?;
    let decoder = tokio::task::spawn_blocking(move || DecodingSink::start(picture))
        .await
        .ok()?
        .inspect_err(|error| tracing::warn!(%error, "call: no video decoder"))
        .ok();
    Some(VideoConfig {
        payload_type: remote.format.payload_type,
        wrapping: remote.wrapping(),
        mtu: video::DEFAULT_MTU,
        local_key,
        remote_key: remote.key,
        source: Box::new(camera),
        sink: Box::new(VideoTee {
            counts: CountingSink { seen },
            decoder,
        }),
        transport: Some(VideoTransport {
            socket,
            remote_addr: path.remote_addr,
            ice: Some(ice),
        }),
        ssrc: Some(ssrc),
    })
}

async fn stun_server(relay: &RelayConfig) -> Option<SocketAddr> {
    let server = relay
        .servers
        .iter()
        .find(|s| s.transport == TurnTransport::Udp)?;
    tokio::net::lookup_host((server.host.as_str(), server.port))
        .await
        .ok()?
        .find(SocketAddr::is_ipv4)
}

/// Asks Teams' TURN service for a relay, only to log whether it works
/// (#63). Media can't go through a relay yet, so it isn't offered.
fn probe_relay(relay: RelayConfig) {
    tokio::spawn(async move {
        match gather_relay_candidate(&relay).await {
            Ok((_, client)) => {
                tracing::info!(lifetime = client.lifetime(), "call: TURN relay allocated");
            }
            Err(e) => tracing::warn!(error = %e, "call: TURN relay allocation failed"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::{Acceptance, CallEnd};

    fn accepted() -> CallSignal {
        CallSignal::Accepted(Box::new(Acceptance {
            sdp_answer: None,
            acknowledgement: None,
            call_leg: None,
            end: None,
        }))
    }

    fn ended() -> CallSignal {
        CallSignal::Ended(CallEnd {
            code: 0,
            sub_code: 0,
            phrase: String::new(),
        })
    }

    fn rejected() -> CallSignal {
        CallSignal::Rejected(CallEnd {
            code: 486,
            sub_code: 0,
            phrase: String::new(),
        })
    }

    #[test]
    fn acceptance_of_a_ringing_call_connects_it() {
        assert_eq!(
            step(Some((Stage::Ringing, Direction::Placed)), &accepted()),
            Step::Connect
        );
    }

    #[test]
    fn a_second_acceptance_is_ignored() {
        assert_eq!(
            step(Some((Stage::Connecting, Direction::Placed)), &accepted()),
            Step::Ignore
        );
        assert_eq!(
            step(Some((Stage::Connected, Direction::Placed)), &accepted()),
            Step::Ignore
        );
    }

    #[test]
    fn end_or_rejection_ends_the_call_at_any_stage() {
        for stage in [Stage::Ringing, Stage::Connecting, Stage::Connected] {
            assert_eq!(step(Some((stage, Direction::Placed)), &ended()), Step::End);
            assert_eq!(
                step(Some((stage, Direction::Placed)), &rejected()),
                Step::End
            );
        }
    }

    #[test]
    fn signals_without_a_call_are_ignored() {
        for signal in [accepted(), ended(), rejected()] {
            assert_eq!(step(None, &signal), Step::Ignore);
        }
    }

    #[test]
    fn unknown_signals_are_ignored() {
        let signal = CallSignal::Other(vec!["something".into()]);
        assert_eq!(
            step(Some((Stage::Ringing, Direction::Placed)), &signal),
            Step::Ignore
        );
    }

    #[test]
    fn remote_media_needs_an_sdes_key() {
        let dtls_only = "v=0\r\nm=audio 5000 RTP/SAVP 0\r\na=ice-ufrag:u\r\na=ice-pwd:p\r\n\
a=fingerprint:sha-256 AA\r\na=candidate:1 1 UDP 2130706431 10.0.0.1 5000 typ host\r\n";
        assert!(RemoteMedia::from_sdp(dtls_only).is_err_and(|e| e.contains("crypto")));
    }

    #[test]
    fn remote_media_reads_key_credentials_and_candidates() {
        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 30]);
        let answer = format!(
            "v=0\r\nm=audio 5000 RTP/SAVP 0\r\na=ice-ufrag:remoteu\r\na=ice-pwd:remotepwd\r\n\
a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key}|2^31\r\n\
a=candidate:1 1 UDP 2130706431 10.0.0.1 5000 typ host\r\n"
        );
        let remote = RemoteMedia::from_sdp(&answer).expect("parses");
        assert_eq!(remote.ice.ufrag, "remoteu");
        assert_eq!(remote.candidates.len(), 1);
        assert_eq!(remote.key.master_key, [7u8; 16]);
    }

    fn av_answer(video_format: &str) -> String {
        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 30]);
        let video_key =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [9u8; 30]);
        format!(
            "v=0\r\nm=audio 5000 RTP/SAVP 0\r\na=ice-ufrag:au\r\na=ice-pwd:apwd\r\n\
a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key}|2^31\r\n\
a=candidate:1 1 UDP 2130706431 10.0.0.1 5000 typ host\r\n\
m=video 5002 RTP/SAVP 122\r\na=ice-ufrag:vu\r\na=ice-pwd:vpwd\r\n\
a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{video_key}|2^31\r\n\
a=rtpmap:122 {video_format}/90000\r\n\
a=candidate:1 1 UDP 2130706431 10.0.0.1 5002 typ host\r\n"
        )
    }

    #[test]
    fn a_microsoft_svc_answer_gets_svc_wrapping_and_the_video_key() {
        let remote = RemoteVideo::from_sdp(&av_answer("X-H264UC")).expect("video");
        assert_eq!(remote.ice.ufrag, "vu");
        assert_eq!(remote.key.master_key, [9u8; 16]);
        assert_eq!(remote.format.payload_type, 122);
        assert!(matches!(remote.wrapping(), Wrapping::MicrosoftSvc(_)));
        assert_eq!(remote.candidates.len(), 1);
    }

    #[test]
    fn a_plain_h264_answer_is_sent_unwrapped() {
        let remote = RemoteVideo::from_sdp(&av_answer("H264")).expect("video");
        assert!(matches!(remote.wrapping(), Wrapping::Plain));
    }

    #[test]
    fn an_answer_without_h264_video_stays_audio_only() {
        assert!(RemoteVideo::from_sdp(&av_answer("H263")).is_none());
    }

    #[test]
    fn the_counting_sink_tells_keyframes_from_other_frames() {
        let seen = Arc::new(VideoCounts::default());
        let mut sink = CountingSink { seen: seen.clone() };
        sink.show(AccessUnit {
            timestamp: 0,
            nals: vec![vec![0x65, 0x88]],
        });
        sink.show(AccessUnit {
            timestamp: 3000,
            nals: vec![vec![0x41, 0x9a]],
        });
        assert_eq!(seen.frames.load(Ordering::Relaxed), 2);
        assert_eq!(seen.keyframes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_microphone_stays_closed_while_muted_or_ringing() {
        assert!(!wants_microphone(Stage::Ringing, false));
        assert!(!wants_microphone(Stage::Connecting, true));
        assert!(!wants_microphone(Stage::Connected, true));
        assert!(wants_microphone(Stage::Connecting, false));
        assert!(wants_microphone(Stage::Connected, false));
    }

    fn test_key() -> SrtpKeyingMaterial {
        srtp::parse_crypto_line(&test_crypto_line()).expect("key")
    }

    fn test_crypto_line() -> String {
        format!(
            "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [1u8; 30])
        )
    }

    async fn test_socket() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind"))
    }

    async fn test_video() -> LocalVideo {
        let socket = test_socket().await;
        let port = socket.local_addr().expect("address").port();
        LocalVideo {
            socket,
            port,
            ice: IceCredentials {
                ufrag: "vu".into(),
                pwd: "vp".into(),
            },
            key: test_key(),
            crypto_line: test_crypto_line(),
            candidates: Vec::new(),
            seen: Arc::default(),
            picture: LatestPicture::default(),
            ssrc: 7,
            camera: VideoSwitch::default(),
            self_view: LatestPicture::default(),
            clock: Arc::new(VideoClock::new().expect("clock")),
            camera_generation: 0,
            camera_wanted: false,
        }
    }

    /// A camera that draws grey at about 30 pictures a second.
    struct Grey;

    impl snak_calls::camera::FrameGrabber for Grey {
        fn grab(&mut self) -> snak_calls::camera::Grab {
            std::thread::sleep(Duration::from_millis(30));
            Ok(snak_calls::encode::RawFrame::tight(
                64,
                36,
                snak_calls::encode::PixelFormat::Gray,
                vec![100; 64 * 36],
            ))
        }
    }

    const TEST_CAMERA: EncoderSettings = EncoderSettings {
        width: 64,
        height: 36,
        frame_rate: 30,
        bitrate_bps: 100_000,
        keyframe_interval: 0,
    };

    /// Camera opens that wait until the test lets each one through, like
    /// a permission prompt the user hasn't answered yet.
    struct Gate {
        entered: std::sync::mpsc::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
        opens: Arc<AtomicU64>,
    }

    fn gated_control() -> (Arc<CallControl>, Gate) {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let opens = Arc::new(AtomicU64::new(0));
        let counted = opens.clone();
        let control = CallControl::with_camera(Arc::new(move |clock, preview| {
            counted.fetch_add(1, Ordering::Relaxed);
            entered_tx.send(()).ok();
            lock(&release_rx).recv().ok();
            CameraSource::start(|| Ok(Grey), TEST_CAMERA, clock, Some(preview))
                .map_err(|e| e.to_string())
        }));
        (
            Arc::new(control),
            Gate {
                entered,
                release,
                opens,
            },
        )
    }

    fn camera_is_on(control: &CallControl) -> bool {
        lock(&control.active)
            .as_ref()
            .and_then(|a| a.video.as_ref())
            .is_some_and(|v| v.camera.is_on())
    }

    fn turn_on_later(
        control: &Arc<CallControl>,
        id: &CallId,
    ) -> tokio::task::JoinHandle<Result<(), ChatError>> {
        let control = control.clone();
        let id = id.clone();
        tokio::spawn(async move { control.set_camera(&id, true).await })
    }

    /// A call on a loopback socket, built the way answering builds one,
    /// with `video` as our side of the video m-line.
    async fn test_call(
        id: &CallId,
        stage: Stage,
        video: Option<LocalVideo>,
        video_up: bool,
    ) -> Active {
        let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
        let port = socket.local_addr().expect("address").port();
        let gathered = Gathered {
            socket,
            port,
            ip: "127.0.0.1".into(),
            candidates: Vec::new(),
            ice: IceCredentials {
                ufrag: "u".into(),
                pwd: "p".into(),
            },
            video: None,
            audio_ssrc: None,
        };
        let crypto = gathered.answer_crypto();
        let mut active = gathered
            .into_active(
                id.clone(),
                "Someone".into(),
                false,
                stage,
                Direction::Answered,
                crypto,
            )
            .expect("active");
        active.video = video;
        active.video_up = video_up;
        active
    }

    async fn active(id: &CallId, stage: Stage) -> Active {
        test_call(id, stage, None, false).await
    }

    fn offer(call_id: &str) -> IncomingOffer {
        crate::calls::parse_incoming_offer(
            call_id,
            &serde_json::json!({
                "callNotification": {
                    "links": { "reject": "https://api.cc.skype.com/call/reject" }
                },
                "conversationInvitation": { "isMultiParty": false }
            }),
        )
        .expect("offer")
    }

    fn negotiation() -> CallSignal {
        CallSignal::Negotiation(Box::new(Negotiation {
            sdp_offer: String::new(),
            media_answer: None,
            video: false,
        }))
    }

    #[test]
    fn the_far_ends_media_connects_a_waiting_answered_call_and_renegotiates_a_running_one() {
        let negotiation = negotiation();
        let answered = |stage| Some((stage, Direction::Answered));
        assert_eq!(step(answered(Stage::Ringing), &negotiation), Step::Connect);
        assert_eq!(
            step(answered(Stage::Connecting), &negotiation),
            Step::Renegotiate
        );
        assert_eq!(
            step(answered(Stage::Connected), &negotiation),
            Step::Renegotiate
        );
        assert_eq!(step(None, &negotiation), Step::Ignore);
    }

    #[test]
    fn a_placed_call_waits_for_its_acceptance_even_after_a_negotiation() {
        let placed = Some((Stage::Ringing, Direction::Placed));
        assert_eq!(step(placed, &negotiation()), Step::Renegotiate);
        assert_eq!(step(placed, &accepted()), Step::Connect);
    }

    #[test]
    fn an_offer_rings_only_when_the_invite_did_not() {
        let now = Instant::now();
        let mut offers = Offers::default();
        offers.rang("c1", now);
        assert!(!offers.keep(offer("c1"), now));
        assert!(offers.keep(offer("c2"), now));
        assert!(offers.take("c1", now).is_some());
        assert!(offers.take("c1", now).is_none());
    }

    #[test]
    fn ringing_calls_expire_after_the_ring_timeout() {
        let now = Instant::now();
        let mut offers = Offers::default();
        offers.keep(offer("c1"), now);
        assert!(offers.take("c1", now + RING_TIMEOUT).is_none());
        offers.keep(offer("c2"), now);
        assert!(offers.take("c2", now + RING_TIMEOUT / 2).is_some());
    }

    #[test]
    fn ringing_calls_are_bounded_and_the_oldest_goes_first() {
        let now = Instant::now();
        let mut offers = Offers::default();
        for n in 0..=OFFERS_KEPT {
            offers.keep(offer(&format!("c{n}")), now);
        }
        assert_eq!(offers.entries.len(), OFFERS_KEPT);
        assert!(offers.take("c0", now).is_none());
        assert!(offers.take(&format!("c{OFFERS_KEPT}"), now).is_some());
    }

    #[test]
    fn a_stopped_call_is_no_longer_answerable() {
        let now = Instant::now();
        let mut offers = Offers::default();
        offers.keep(offer("c1"), now);
        offers.forget("c1");
        assert!(offers.take("c1", now).is_none());
    }

    #[tokio::test]
    async fn an_offer_without_a_ring_raises_one_for_the_app() {
        let control = CallControl::default();
        let event = control.keep_offer(offer("c1"));
        assert!(matches!(
            event,
            Some(Event::IncomingCall { ref call, ref caller, group: false })
                if call.0 == "c1" && caller.is_empty()
        ));
        control.rang("c2");
        assert!(control.keep_offer(offer("c2")).is_none());
    }

    #[tokio::test]
    async fn the_caller_hanging_up_ends_a_call_being_answered() {
        let control = Arc::new(CallControl::default());
        let (tx, mut rx) = mpsc::channel(4);
        control.set_events(tx);
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Ringing).await);
        control
            .on_call_stopped("c1", CallStopReason::AnsweredElsewhere)
            .await;
        assert!(lock(&control.active).is_some());
        control.on_call_stopped("c1", CallStopReason::Ended).await;
        assert!(lock(&control.active).is_none());
        assert!(matches!(rx.recv().await, Some(Event::CallEnded(ref c)) if *c == id));
    }

    #[tokio::test]
    async fn a_stopped_call_drops_its_offer() {
        let control = CallControl::default();
        control.keep_offer(offer("c1"));
        control.on_call_stopped("c1", CallStopReason::Ended).await;
        assert!(lock(&control.offers).take("c1", Instant::now()).is_none());
    }

    #[tokio::test]
    async fn answers_repeat_our_transport_for_every_offer() {
        let id = CallId("c1".into());
        let call = active(&id, Stage::Connected).await;
        let offer = remote_offer("ru", "rp", 1, "10.0.0.1 3480");
        let first = call.answer_to(&offer).expect("answer");
        let again = call.answer_to(&offer).expect("answer");
        assert_eq!(first, again);
        assert!(first.contains(&format!("m=audio {} RTP/SAVP 0", call.audio_port)));
        let key = call
            .audio_crypto
            .split_once(' ')
            .map(|(_, k)| k)
            .unwrap_or_default();
        assert!(first.contains(&format!("a=crypto:7 {key}")));
        assert!(first.contains("m=x-data 0 RTP/SAVP 127"));
        assert!(!sdp::accepts_video(&first));
        assert!(call.answer_to("v=0\r\nm=audio 1 RTP/SAVP 102\r\n").is_err());
    }

    fn remote_offer(ufrag: &str, pwd: &str, key_byte: u8, candidate: &str) -> String {
        let key =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [key_byte; 30]);
        format!(
            "v=0\r\nm=audio 3480 RTP/SAVP 102 0\r\na=mid:audio_0\r\n\
a=ice-ufrag:{ufrag}\r\na=ice-pwd:{pwd}\r\n\
a=crypto:7 AES_CM_128_HMAC_SHA1_80 inline:{key}|2^31\r\n\
a=candidate:1 1 UDP 2130706431 {candidate} typ host\r\n\
m=x-data 3480 RTP/SAVP 127\r\n"
        )
    }

    #[test]
    fn a_renegotiation_names_what_moved_in_the_far_ends_media() {
        let summary =
            |offer: &str| RemoteSummary::of(&RemoteMedia::from_sdp(offer).expect("media"));
        let running = summary(&remote_offer("ru", "rp", 1, "10.0.0.1 3480"));
        assert!(running.changes(&running.clone()).is_empty());
        assert_eq!(
            running.changes(&summary(&remote_offer("rx", "rp", 1, "10.0.0.1 3480"))),
            ["ICE credentials"]
        );
        assert_eq!(
            running.changes(&summary(&remote_offer("ru", "rp", 2, "10.0.0.1 3480"))),
            ["SRTP key"]
        );
        assert_eq!(
            running.changes(&summary(&remote_offer("ru", "rp", 1, "10.0.0.2 3480"))),
            ["candidates"]
        );
    }

    #[test]
    fn an_ice_lite_far_end_is_noticed() {
        let offer = remote_offer("ru", "rp", 1, "10.0.0.1 3480");
        assert!(!RemoteMedia::from_sdp(&offer).expect("media").ice_lite);
        let lite = offer.replacen("m=audio", "a=ice-lite\r\nm=audio", 1);
        assert!(RemoteMedia::from_sdp(&lite).expect("media").ice_lite);
    }

    #[tokio::test]
    async fn ending_a_call_hands_back_the_reject_link_when_there_is_no_end() {
        let control = CallControl::default();
        let id = CallId("c1".into());
        let mut call = active(&id, Stage::Ringing).await;
        call.reject = Url::parse("https://api.flightproxy.teams.microsoft.com/reject").ok();
        *lock(&control.active) = Some(call);
        let farewell = control.finish(&id).await.expect("ended");
        assert!(farewell.end.is_none());
        assert!(farewell.reject.is_some());
    }

    #[test]
    fn a_call_that_stopped_ringing_stays_known_as_stopped_for_a_while() {
        let now = Instant::now();
        let mut offers = Offers::default();
        offers.keep(offer("c1"), now);
        assert!(offers.peek("c1", now).is_some());
        assert!(offers.peek("c1", now).is_some());
        offers.stop("c1", true, now);
        assert!(offers.peek("c1", now).is_none());
        assert!(offers.was_stopped("c1", now));
        assert!(!offers.was_stopped("c2", now));
        assert!(!offers.was_stopped("c1", now + RING_TIMEOUT));
    }

    #[test]
    fn answered_elsewhere_drops_the_offer_but_is_not_a_hang_up() {
        let now = Instant::now();
        let mut offers = Offers::default();
        offers.keep(offer("c1"), now);
        offers.stop("c1", false, now);
        assert!(offers.peek("c1", now).is_none());
        assert!(!offers.was_stopped("c1", now));
    }

    #[tokio::test]
    async fn a_hang_up_while_answering_ends_the_installed_call() {
        let control = CallControl::default();
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Ringing).await);
        assert!(control.check_still_ringing(&id).is_ok());
        control.on_call_stopped("c1", CallStopReason::Ended).await;
        assert!(control.check_still_ringing(&id).is_err());
        assert!(lock(&control.active).is_none());
    }

    #[tokio::test]
    async fn answered_elsewhere_while_answering_leaves_our_answer_running() {
        let control = CallControl::default();
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Ringing).await);
        control
            .on_call_stopped("c1", CallStopReason::AnsweredElsewhere)
            .await;
        assert!(control.check_still_ringing(&id).is_ok());
        assert!(lock(&control.active).is_some());
    }

    #[tokio::test]
    async fn the_ring_raised_from_an_offer_names_the_caller() {
        let control = CallControl::default();
        let named = crate::calls::parse_incoming_offer(
            "c9",
            &serde_json::json!({
                "callNotification": { "from": { "displayName": "Maja Holm" } }
            }),
        )
        .expect("offer");
        assert!(matches!(
            control.keep_offer(named),
            Some(Event::IncomingCall { ref caller, .. }) if caller == "Maja Holm"
        ));
    }

    #[tokio::test]
    async fn signals_end_the_active_call_and_tell_the_app() {
        let control = Arc::new(CallControl::default());
        let (tx, mut rx) = mpsc::channel(4);
        control.set_events(tx);
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Ringing).await);
        assert!(control.finish(&CallId("other".into())).await.is_none());
        assert!(lock(&control.active).is_some());
        control.finish(&id).await;
        assert!(lock(&control.active).is_none());
        assert!(matches!(rx.recv().await, Some(Event::CallEnded(ref c)) if *c == id));
    }

    #[tokio::test]
    async fn a_mute_while_media_was_starting_is_applied_once_it_runs() {
        let mut active = test_call(&CallId("c1".into()), Stage::Connecting, None, false).await;
        let media = MediaSession::start(
            SessionConfig {
                socket: active.socket.clone(),
                remote_addr: "127.0.0.1:9".parse().expect("address"),
                local_key: test_key(),
                remote_key: test_key(),
                ice: None,
                video: None,
                ssrc: None,
            },
            Box::new(SilenceSource),
            Box::new(snak_calls::media::NullSink),
        )
        .expect("media starts");
        media.set_muted(false);
        active.muted = true;
        active.install_media(media);
        let media = active.media.take().expect("media kept");
        assert!(media.is_muted());
        assert!(active.microphone.is_closed());
        assert_eq!(active.stage, Stage::Connected);
        media.stop().await;
    }

    #[tokio::test]
    async fn the_camera_needs_a_call_whose_answer_took_video() {
        let control = CallControl::default();
        let id = CallId("c1".into());
        assert!(control.set_camera(&id, true).await.is_err());

        *lock(&control.active) = Some(test_call(&id, Stage::Connected, None, false).await);
        let error = control
            .set_camera(&id, true)
            .await
            .expect_err("no video m-line");
        assert!(error.to_string().contains("video"), "{error}");

        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Ringing, Some(video), false).await);
        let error = control
            .set_camera(&id, true)
            .await
            .expect_err("still ringing");
        assert!(error.to_string().contains("connects"), "{error}");

        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), false).await);
        let error = control
            .set_camera(&id, true)
            .await
            .expect_err("answer declined video");
        assert!(error.to_string().contains("didn't take video"), "{error}");
    }

    #[tokio::test]
    async fn turning_a_camera_off_that_never_came_on_is_fine() {
        let control = CallControl::default();
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        control.set_camera(&id, false).await.expect("off");
        assert!(control.local_picture(&id).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_video_during_a_slow_open_keeps_the_camera_off() {
        let (control, gate) = gated_control();
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        let on = turn_on_later(&control, &id);
        gate.entered.recv().expect("open started");
        control.set_camera(&id, false).await.expect("off");
        gate.release.send(()).expect("release");
        on.await.expect("task").expect("superseded, not an error");
        assert!(!camera_is_on(&control));
        assert!(control.local_picture(&id).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn on_off_on_leaves_exactly_the_last_camera_running() {
        let (control, gate) = gated_control();
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        let first = turn_on_later(&control, &id);
        gate.entered.recv().expect("first open started");
        control.set_camera(&id, false).await.expect("off");
        let second = turn_on_later(&control, &id);
        gate.entered.recv().expect("second open started");
        gate.release.send(()).expect("release");
        gate.release.send(()).expect("release");
        first.await.expect("task").expect("first");
        second.await.expect("task").expect("second");
        assert!(camera_is_on(&control));
        assert_eq!(gate.opens.load(Ordering::Relaxed), 2);
        control.set_camera(&id, false).await.expect("off");
        assert!(!camera_is_on(&control));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hanging_up_during_a_slow_open_drops_the_camera() {
        let (control, gate) = gated_control();
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        let on = turn_on_later(&control, &id);
        gate.entered.recv().expect("open started");
        control.finish(&id).await;
        gate.release.send(()).expect("release");
        assert!(on.await.expect("task").is_err());
        assert!(lock(&control.active).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_opened_camera_shows_in_the_self_view() {
        let (control, gate) = gated_control();
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        gate.release.send(()).expect("release");
        control.set_camera(&id, true).await.expect("on");
        assert!(camera_is_on(&control));
        let started = std::time::Instant::now();
        while control.local_picture(&id).is_none() {
            assert!(started.elapsed() < Duration::from_secs(5), "no self-view");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!control.camera_stopped(&id));
    }

    #[test]
    fn an_x_h264uc_peer_is_told_the_size_the_encoder_sends() {
        let layout = svc_layout(EncoderSettings::CALL);
        assert_eq!((layout.coded_width, layout.coded_height), (640, 360));
        assert_eq!((layout.display_width, layout.display_height), (640, 360));
        assert_eq!(layout.bitrate, 600_000);
        assert_eq!(layout.fps_idx, 4);
        assert!(layout.constrained_baseline);
    }
}
