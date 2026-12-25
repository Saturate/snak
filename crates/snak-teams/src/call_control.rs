// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! One call at a time, from placing it to hanging up: builds the offer,
//! drives [`TeamsCalls`], runs ICE once the far end accepts, and starts the
//! media session. Turns call signals into [`Event::CallConnected`] and
//! [`Event::CallEnded`].

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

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
use crate::calls::{Acceptance, CallSignal, Callee, TeamsCalls};
use crate::client::TeamsClient;
use crate::error::CoreError;
use crate::trouter::{PushSession, random_uuid};

/// How long a placed call may go unanswered before Snak gives up.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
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
    /// Placed, waiting for the far end to pick up.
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
    End,
}

/// The call state machine, without the sockets: what to do with `signal`
/// when the active call is at `stage` (`None` when there is none).
pub(crate) fn step(stage: Option<Stage>, signal: &CallSignal) -> Step {
    match (stage, signal) {
        (None, _) => Step::Ignore,
        (Some(Stage::Ringing), CallSignal::Accepted(_)) => Step::Connect,
        (Some(_), CallSignal::Accepted(_)) => Step::Ignore,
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
    end: Option<Url>,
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
    ice: IceCredentials,
    key: SrtpKeyingMaterial,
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

pub(crate) struct CallControl {
    active: Mutex<Option<Active>>,
    events: Mutex<Option<mpsc::Sender<Event>>>,
    calls: Mutex<Option<Arc<TeamsCalls>>>,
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

        let local_ice = IceCredentials {
            ufrag: sdp::generate_ice_ufrag(),
            pwd: sdp::generate_ice_pwd(),
        };
        let local_ip = candidates
            .first()
            .map_or_else(sdp::get_local_ip, |c| c.address.clone());
        let video_socket = if offer_video() && !tone {
            Some(open_video_socket().await?)
        } else {
            None
        };
        let (offer_sdp, local_key, video, audio_ssrc) = match video_socket {
            Some((socket, video_candidates)) => {
                let video_ice = IceCredentials {
                    ufrag: sdp::generate_ice_ufrag(),
                    pwd: sdp::generate_ice_pwd(),
                };
                let (audio_ssrc, video_ssrc) = (random_ssrc(), random_ssrc());
                let video_port = socket
                    .local_addr()
                    .map_err(|e| other(format!("video socket has no address: {e}")))?
                    .port();
                let offer = sdp::generate_av_sdp_offer(&sdp::AvSdpParams {
                    local_ip: &local_ip,
                    audio_port: local_addr.port(),
                    video_port,
                    audio_ufrag: &local_ice.ufrag,
                    audio_pwd: &local_ice.pwd,
                    video_ufrag: &video_ice.ufrag,
                    video_pwd: &video_ice.pwd,
                    audio_candidates: &candidates,
                    video_candidates: &video_candidates,
                    video_ssrc_base: video_ssrc,
                    audio_ssrc,
                });
                let audio_key = srtp::parse_crypto_line(&offer.audio_crypto_line)
                    .map_err(|e| other(format!("bad local SRTP key: {e}")))?;
                let video_key = srtp::parse_crypto_line(&offer.video_crypto_line)
                    .map_err(|e| other(format!("bad local video SRTP key: {e}")))?;
                let video = LocalVideo {
                    socket: Arc::new(socket),
                    ice: video_ice,
                    key: video_key,
                    seen: Arc::default(),
                    picture: LatestPicture::default(),
                    ssrc: video_ssrc,
                    camera: VideoSwitch::default(),
                    self_view: LatestPicture::default(),
                    clock: Arc::new(
                        VideoClock::new().map_err(|e| other(format!("no video clock: {e}")))?,
                    ),
                    camera_generation: 0,
                    camera_wanted: false,
                };
                (offer.sdp, audio_key, Some(video), Some(audio_ssrc))
            }
            None => {
                let offer = sdp::generate_sdp_offer(
                    &local_ip,
                    local_addr.port(),
                    &local_ice.ufrag,
                    &local_ice.pwd,
                    &candidates,
                );
                let key = srtp::parse_crypto_line(&offer.crypto_line)
                    .map_err(|e| other(format!("bad local SRTP key: {e}")))?;
                (offer.sdp, key, None, None)
            }
        };

        let id = CallId(random_uuid());
        {
            let mut active = lock(&self.active);
            if active.is_some() {
                return Err(other("a call is already running"));
            }
            *active = Some(Active {
                id: id.clone(),
                with,
                tone,
                stage: Stage::Ringing,
                socket: Arc::new(socket),
                local_key,
                local_ice,
                end: None,
                media: None,
                muted: false,
                microphone: MicSlot::default(),
                echo: EchoReference::default(),
                heard: Arc::new(AtomicU64::new(0)),
                video,
                video_up: false,
                audio_ssrc,
            });
        }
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
            lock(&self.active).take();
            return Err(e.into());
        }
        tracing::debug!("call: placed; waiting for the far end");
        self.end_if_unanswered(id.clone());
        Ok(id)
    }

    fn end_if_unanswered(self: &Arc<Self>, id: CallId) {
        let control = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(ANSWER_TIMEOUT).await;
            let still_ringing = lock(&control.active)
                .as_ref()
                .is_some_and(|a| a.id == id && a.stage == Stage::Ringing);
            if still_ringing {
                tracing::warn!("call: no acceptance arrived; giving up");
                control.finish(&id).await;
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
        let stage = lock(&self.active).as_ref().map(|a| a.stage);
        match (&signal, step(stage, &signal)) {
            (CallSignal::Other(keys), _) => {
                tracing::debug!(?keys, "call: signal not acted on");
            }
            (_, Step::Ignore) => tracing::debug!(?stage, "call: signal ignored"),
            (CallSignal::Accepted(acceptance), Step::Connect) => {
                tracing::debug!("call: accepted");
                if let Err(e) = self.connect(client, session, acceptance).await {
                    tracing::warn!(error = %e, "call: connecting failed");
                    let id = lock(&self.active).as_ref().map(|a| a.id.clone());
                    if let Some(id) = id {
                        self.hang_up(client, &id).await.ok();
                    }
                }
            }
            (CallSignal::Rejected(end) | CallSignal::Ended(end), _) => {
                tracing::debug!(
                    code = end.code,
                    sub_code = end.sub_code,
                    "call: ended by Teams"
                );
                let id = lock(&self.active).as_ref().map(|a| a.id.clone());
                if let Some(id) = id {
                    self.finish(&id).await;
                }
            }
            (_, _) => {}
        }
    }

    async fn connect(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        session: Option<PushSession>,
        acceptance: &Acceptance,
    ) -> Result<(), String> {
        let (id, socket, local_ice, local_key) = {
            let mut active = lock(&self.active);
            let active = active.as_mut().ok_or("call went away")?;
            active.stage = Stage::Connecting;
            active.end = acceptance.end_url();
            (
                active.id.clone(),
                active.socket.clone(),
                active.local_ice.clone(),
                active.local_key.clone(),
            )
        };
        if let Some(session) = &session {
            let calls = self.teams_calls(client).map_err(|e| e.to_string())?;
            calls
                .confirm(session, acceptance)
                .await
                .map_err(|e| format!("confirming failed: {}", kind(&e)))?;
            tracing::debug!("call: acceptance confirmed");
        }
        let answer = acceptance
            .sdp_answer
            .as_deref()
            .ok_or("acceptance carried no SDP answer")?;
        let remote = RemoteMedia::from_sdp(answer)?;
        tracing::debug!(candidates = remote.candidates.len(), "call: answer read");

        let agent = IceAgent::new(local_ice.clone(), remote.ice.clone(), true)
            .map_err(|e| e.to_string())?;
        let path = agent
            .check_connectivity(&socket, &remote.candidates)
            .await
            .map_err(|_| "ICE failed: no candidate pair answered".to_string())?;
        tracing::debug!("call: ICE connected");

        let ice_for_media =
            IceAgent::new(local_ice, remote.ice, true).map_err(|e| e.to_string())?;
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
            Some(local) => connect_video(local, answer).await,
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
    async fn finish(&self, id: &CallId) -> Option<Url> {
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
        active.end
    }

    pub(crate) async fn hang_up(
        &self,
        client: &Arc<TeamsClient>,
        id: &CallId,
    ) -> Result<(), ChatError> {
        let end = self.finish(id).await;
        let Some(end) = end else {
            tracing::debug!("call: no end link yet; dropped locally");
            return Ok(());
        };
        let calls = self.teams_calls(client)?;
        calls.hang_up(&end).await.map_err(|e| {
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
                    "video in calls is off: start Snak with SNAK_CALL_VIDEO=1 and place a new call"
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
}

impl RemoteMedia {
    fn from_sdp(answer: &str) -> Result<Self, String> {
        let info = sdp::parse_sdp_offer(answer).map_err(|e| format!("bad SDP answer: {e}"))?;
        let key = info
            .crypto_lines
            .iter()
            .find_map(|line| srtp::parse_crypto_line(line).ok())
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
        let key = info
            .crypto_lines
            .iter()
            .find_map(|line| srtp::parse_crypto_line(line).ok())?;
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
async fn connect_video(local: LocalVideoParts, answer: &str) -> Option<VideoConfig> {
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
    let agent = IceAgent::new(local_ice.clone(), remote.ice.clone(), true).ok()?;
    let Ok(path) = agent.check_connectivity(&socket, &remote.candidates).await else {
        tracing::warn!("call: video ICE failed; audio only");
        return None;
    };
    tracing::debug!(
        svc = remote.format.microsoft_svc,
        "call: video ICE connected"
    );
    let ice = IceAgent::new(local_ice, remote.ice.clone(), true).ok()?;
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
    use crate::calls::CallEnd;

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
        assert_eq!(step(Some(Stage::Ringing), &accepted()), Step::Connect);
    }

    #[test]
    fn a_second_acceptance_is_ignored() {
        assert_eq!(step(Some(Stage::Connecting), &accepted()), Step::Ignore);
        assert_eq!(step(Some(Stage::Connected), &accepted()), Step::Ignore);
    }

    #[test]
    fn end_or_rejection_ends_the_call_at_any_stage() {
        for stage in [Stage::Ringing, Stage::Connecting, Stage::Connected] {
            assert_eq!(step(Some(stage), &ended()), Step::End);
            assert_eq!(step(Some(stage), &rejected()), Step::End);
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
        assert_eq!(step(Some(Stage::Ringing), &signal), Step::Ignore);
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
        srtp::parse_crypto_line(&format!(
            "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [1u8; 30])
        ))
        .expect("key")
    }

    async fn test_socket() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind"))
    }

    async fn test_video() -> LocalVideo {
        LocalVideo {
            socket: test_socket().await,
            ice: IceCredentials {
                ufrag: "vu".into(),
                pwd: "vp".into(),
            },
            key: test_key(),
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

    async fn test_call(
        id: &CallId,
        stage: Stage,
        video: Option<LocalVideo>,
        video_up: bool,
    ) -> Active {
        Active {
            id: id.clone(),
            with: "Someone".into(),
            tone: false,
            stage,
            socket: test_socket().await,
            local_key: test_key(),
            local_ice: IceCredentials {
                ufrag: "u".into(),
                pwd: "p".into(),
            },
            end: None,
            media: None,
            muted: false,
            microphone: MicSlot::default(),
            echo: EchoReference::default(),
            heard: Arc::new(AtomicU64::new(0)),
            video,
            video_up,
            audio_ssrc: None,
        }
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
    async fn signals_end_the_active_call_and_tell_the_app() {
        let control = Arc::new(CallControl::default());
        let (tx, mut rx) = mpsc::channel(4);
        control.set_events(tx);
        let id = CallId("c1".into());
        *lock(&control.active) = Some(test_call(&id, Stage::Ringing, None, false).await);
        assert!(control.finish(&CallId("other".into())).await.is_none());
        assert!(lock(&control.active).is_some());
        control.finish(&id).await;
        assert!(lock(&control.active).is_none());
        assert!(matches!(rx.recv().await, Some(Event::CallEnded(ref c)) if *c == id));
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
