// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! One call at a time, from placing or answering it to hanging up: builds
//! the offer or answer, drives [`TeamsCalls`], runs ICE once both sides
//! know each other's media, and starts the media session. Keeps ringing
//! calls answerable until they stop ringing. Turns call signals into
//! [`Event::CallConnected`] and [`Event::CallEnded`]. Keeps an active call
//! alive with Teams, and follows the far end when a renegotiation moves its
//! media.

use std::collections::VecDeque;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use reqwest::Url;
use snak_calls::camera::{CameraSource, camera_in_use, camera_names};
use snak_calls::decode::{DecodingSink, LatestPicture, Picture};
use snak_calls::devices::{EchoReference, Microphone, Speaker, microphone_names, speaker_names};
use snak_calls::dtls::{DtlsIdentity, DtlsParams, DtlsRole, Fingerprint, Setup};
use snak_calls::encode::EncoderSettings;
use snak_calls::ice::{self, IceAgent, IceCandidate, IceCredentials};
use snak_calls::media::{
    AudioSink, AudioSource, FarEnd, Keying, MediaSession, SessionConfig, SilenceSource, Stream,
    SwitchedSource, ToneSource, VideoConfig, VideoSink, VideoSwitch, VideoTransport,
};
use snak_calls::sdp;
use snak_calls::srtp::{self, SrtpKeyingMaterial};
use snak_calls::turn::{RelayConfig, TurnTransport, gather_relay_candidate};
use snak_calls::video::{self, AccessUnit, SvcConfig, VideoClock, Wrapping};
use snak_chat::{CallDevices, CallId, ChatError, DeviceKind, Event};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

use crate::call_audio::{AnyMicrophone, CallSource, LiveSink, MicSlot};
use crate::calls::{
    AttachedCall, CallSignal, Callbacks, Callee, Caller, IncomingOffer, KeepAlive, Leave,
    Negotiation, PlacedCall, TeamsCalls, acceptance_acknowledgement_body,
};
use crate::client::TeamsClient;
use crate::error::CoreError;
use crate::trouter::{AcceptanceReply, CallStopReason, PushSession, random_uuid};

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
/// How long a stream's DTLS handshake may take once ICE has a path.
/// Generous: a lost flight waits seconds for its retransmit.
const DTLS_TIMEOUT: Duration = Duration::from_secs(30);
/// A placed call's offer lets the answer pick the DTLS role.
const PLACING_SETUP: Setup = Setup::Actpass;
/// Accepting with our own offer commits to the DTLS client role, as the
/// web client's acceptance does; Teams' offers that follow say `passive`.
const ACCEPTING_SETUP: Setup = Setup::Active;
const SOUND_TEST: &str = "Sound test";
/// Offering video to Teams is unproven against a live call, so it stays
/// off unless `SNAK_CALL_VIDEO=1` asks for it.
fn offer_video() -> bool {
    std::env::var_os("SNAK_CALL_VIDEO").is_some_and(|v| v == "1")
}

/// Where a call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Waiting for the far end: to pick up a placed call, or to send its
    /// media for one we accepted with our own offer.
    Ringing,
    /// Our answer to an inline offer is on its way and Teams hasn't taken
    /// it yet, so the microphone stays closed as while ringing.
    Answering,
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
    /// This call's DTLS certificate, for every stream and renegotiation.
    dtls: Arc<DtlsIdentity>,
    audio_candidates: Vec<IceCandidate>,
    direction: Direction,
    end: Option<Url>,
    /// Where to turn the leg down when there is no `end` link to hang up.
    reject: Option<Url>,
    /// How to leave the call's conversation, the web client's way to end
    /// a call.
    leave: Option<Leave>,
    /// Us as this call's participant: one participant id for every
    /// request about the call.
    caller: Option<Caller>,
    /// What a placed call does once Teams accepts it.
    on_acceptance: Option<OnAcceptance>,
    /// Teams accepted this placed call before placing it had finished, so
    /// what it does once accepted runs as soon as placing hands it over.
    accepted_early: bool,
    /// Adding the callee and reporting our endpoint once Teams accepted;
    /// stopped when the call ends.
    joining: Option<tokio::task::AbortHandle>,
    /// Where the push loop finds its reply to Teams' acceptance of this
    /// placed call; cleared when the call ends.
    acceptance_reply: Option<Arc<AcceptanceReply>>,
    /// Answered from an inline offer: no participant of ours joined its
    /// conversation, so the leg's `end` goes first.
    end_first: bool,
    /// Our answers to the far end's media, queued in the order its offers
    /// came, so they go out in that order.
    answers: AnswerQueue,
    /// Counts the far end's offers; only the newest is applied.
    generation: u64,
    /// The newest offer that came before media ran, with its generation,
    /// applied once media runs unless a newer one came meanwhile.
    pending_offer: Option<(String, u64)>,
    /// The ICE restart a renegotiation started; a newer offer or the end of
    /// the call stops it.
    restart: Option<tokio::task::AbortHandle>,
    /// Connecting media; the end of the call stops it wherever it is, so a
    /// call ended meanwhile never starts media and drops any device it was
    /// opening.
    connecting: Option<tokio::task::AbortHandle>,
    /// What the far end's media looked like when the session started.
    remote: Option<RemoteSummary>,
    media: Option<MediaSession>,
    muted: bool,
    /// Opened on the first unmute once the call is answered, then kept.
    microphone: MicSlot,
    /// Opened as media starts; replaced when another speaker is chosen.
    speaker: SpeakerSlot,
    /// What the speaker played, for the microphone's echo canceller.
    echo: EchoReference,
    heard: Arc<AtomicU64>,
    video: Option<LocalVideo>,
    /// The answer took video and its ICE connected, so the session sends
    /// whatever the camera switch holds.
    video_up: bool,
    /// The audio SSRC our offer advertised, if it advertised one.
    audio_ssrc: Option<u32>,
    /// What the far end's video looked like when its ICE connected.
    remote_video: Option<RemoteSummary>,
    /// Our ICE role once the first checks settled it; restarts keep it.
    controlling: bool,
    /// The periodic keep-alive to Teams, stopped when the call ends.
    keep_alive: Option<tokio::task::AbortHandle>,
    /// Watches audio's keys for good from connect to the end of the call,
    /// whatever renegotiation started the handshake that fails.
    audio_watch: Option<tokio::task::AbortHandle>,
    /// The same for video.
    video_watch: Option<tokio::task::AbortHandle>,
    /// Video lost its keys for good: answers refuse it from then on.
    video_dropped: bool,
}

/// A placed call's conversation, and the callee still to add to it, for
/// what the web client does once Teams accepts its call: add the sound
/// test bot, then tell the conversation what its endpoint can do.
#[derive(Debug, Clone)]
struct OnAcceptance {
    placed: PlacedCall,
    add: Option<Callee>,
    session: PushSession,
}

impl Active {
    /// A newer offer from the far end: counts it and stops any ICE restart
    /// an older one started, at once, so it can't move the path anymore.
    /// Returns the offer's generation.
    fn supersede(&mut self) -> u64 {
        self.generation += 1;
        if let Some(restart) = self.restart.take() {
            restart.abort();
        }
        if let Some(media) = &self.media {
            let far = media.far_end();
            far.cancel_restart(Stream::Audio);
            far.cancel_restart(Stream::Video);
        }
        self.generation
    }

    /// Keeps the started media and applies the mute state as it is now:
    /// it may have changed while media was starting, when there was no
    /// session yet to tell.
    fn install_media(
        &mut self,
        media: MediaSession,
        open: &MicrophoneOpener,
        chosen: &Arc<Mutex<DeviceChoice>>,
        trouble: DeviceTrouble,
    ) {
        media.set_muted(self.muted);
        if wants_microphone(Stage::Connected, self.muted) {
            open_microphone(open, &self.microphone, &self.echo, chosen, trouble);
        }
        self.media = Some(media);
        self.stage = Stage::Connected;
    }

    /// Gives video up for the rest of the call: no keys, no driver, no
    /// running far end to follow, and answers refuse it. Audio goes on.
    fn drop_video(&mut self, kind: &'static str) {
        if self.video_dropped {
            return;
        }
        tracing::warn!(kind, "call: video goes dark; audio goes on");
        if let Some(media) = &self.media {
            media.far_end().drop_keys(Stream::Video).ok();
        }
        if let Some(watch) = self.video_watch.take() {
            watch.abort();
        }
        self.remote_video = None;
        self.video_up = false;
        self.video_dropped = true;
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
    /// `camera_generation`, readable without the call's lock, so a camera
    /// open retrying on its own thread can tell it is no longer wanted. It
    /// also moves when the call ends.
    camera_ticket: Arc<AtomicU64>,
    camera_wanted: bool,
    /// Which camera runs, as [`CameraResolver`] named it, so choosing
    /// another name for the same device keeps it running.
    camera_in_use: Option<String>,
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

/// Where a call's speaker lives, so one chosen mid-call can take over
/// from the one the session started with. Clones share it.
struct SpeakerSlot<S = Box<dyn LiveSink>>(Arc<Mutex<SpeakerState<S>>>);

impl<S> Clone for SpeakerSlot<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<S> Default for SpeakerSlot<S> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(SpeakerState {
            speaker: None,
            generation: 0,
        })))
    }
}

struct SpeakerState<S> {
    speaker: Option<S>,
    /// Grows with every open; zero until the first. An open that finishes
    /// after a newer one started is thrown away.
    generation: u64,
}

impl<S: Send + 'static> SpeakerSlot<S> {
    /// Starts an open and returns its number for [`SpeakerSlot::install`].
    fn begin(&self) -> u64 {
        let mut state = lock(&self.0);
        state.generation += 1;
        state.generation
    }

    fn started(&self) -> bool {
        lock(&self.0).generation > 0
    }

    /// Puts the speaker from open `generation` in place unless a newer open
    /// started since, and forgets what the old one played so the echo
    /// canceller only hears the new one. Returns what is left over, the
    /// old speaker or the stale new one, for the caller to drop outside
    /// the lock.
    fn install(&self, generation: u64, speaker: S, echo: &EchoReference) -> Option<S> {
        let mut state = lock(&self.0);
        if state.generation != generation {
            return Some(speaker);
        }
        let old = state.speaker.replace(speaker);
        echo.clear();
        old
    }

    fn is_current(&self, generation: u64) -> bool {
        lock(&self.0).generation == generation
    }
}

/// Opens the chosen speaker, or the default, off the runtime, and installs
/// it in `slot` unless a newer open overtook it. The choice is read once
/// the open is under way, so one made meanwhile is never lost. When the
/// new speaker can't open the old one keeps playing and the error comes
/// back; an overtaken open counts as done.
async fn open_speaker(
    open: &SpeakerOpener,
    slot: &SpeakerSlot,
    echo: &EchoReference,
    chosen: &Arc<Mutex<DeviceChoice>>,
) -> Result<(), String> {
    let open = open.clone();
    open_speaker_with(slot, echo, chosen, move |echo, name| open(echo, name)).await
}

/// [`open_speaker`] for any kind of speaker.
async fn open_speaker_with<S: Send + 'static>(
    slot: &SpeakerSlot<S>,
    echo: &EchoReference,
    devices: &Arc<Mutex<DeviceChoice>>,
    open: impl FnOnce(EchoReference, Option<String>) -> Result<S, String> + Send + 'static,
) -> Result<(), String> {
    let generation = slot.begin();
    let name = lock(devices).get(DeviceKind::Speaker);
    let recorder = echo.clone();
    let opened = tokio::task::spawn_blocking(move || open(recorder, name))
        .await
        .map_err(|_| "speaker thread failed".to_string())
        .and_then(|opened| opened);
    let speaker = match opened {
        Ok(speaker) => speaker,
        Err(error) => {
            tracing::debug!(%error, "call: no speaker");
            return if slot.is_current(generation) {
                Err(error)
            } else {
                Ok(())
            };
        }
    };
    let leftover = slot.install(generation, speaker, echo);
    if leftover.is_some() {
        tokio::task::spawn_blocking(move || drop(leftover));
    }
    Ok(())
}

/// Plays the far end on the speaker, when there is one, and counts what
/// was heard for the log.
struct CallSink {
    level: LevelSink,
    speaker: SpeakerSlot,
}

impl AudioSink for CallSink {
    fn play(&mut self, frame: Vec<i16>) {
        self.level.play(frame.clone());
        let mut state = lock(&self.speaker.0);
        if state.speaker.as_ref().is_some_and(|s| s.is_lost()) {
            tracing::warn!("call: speaker lost; the far end is no longer played");
            state.speaker = None;
        }
        if let Some(speaker) = state.speaker.as_mut() {
            speaker.play(frame);
        }
    }
}

/// The devices the user chose, by name; `None` is the system default.
#[derive(Default, Clone)]
struct DeviceChoice {
    microphone: Option<String>,
    speaker: Option<String>,
    camera: Option<String>,
}

impl DeviceChoice {
    fn get(&self, kind: DeviceKind) -> Option<String> {
        match kind {
            DeviceKind::Microphone => self.microphone.clone(),
            DeviceKind::Speaker => self.speaker.clone(),
            DeviceKind::Camera => self.camera.clone(),
        }
    }

    fn set(&mut self, kind: DeviceKind, name: Option<String>) {
        let slot = match kind {
            DeviceKind::Microphone => &mut self.microphone,
            DeviceKind::Speaker => &mut self.speaker,
            DeviceKind::Camera => &mut self.camera,
        };
        *slot = name;
    }
}

/// Every microphone, speaker and camera the system lists. Blocks.
fn list_devices() -> CallDevices {
    CallDevices {
        microphones: microphone_names(),
        speakers: speaker_names(),
        cameras: camera_names(),
    }
}

/// Whether the microphone should be open: unmuted, and the call answered
/// on both sides, so it isn't on while the call rings or our answer is
/// still on its way.
fn wants_microphone(stage: Stage, muted: bool) -> bool {
    !muted && matches!(stage, Stage::Connecting | Stage::Connected)
}

/// Opens the chosen microphone, reading the choice once the slot is marked
/// opening, so one made meanwhile is never lost.
/// Tells the app that a device of a call didn't open. Never blocks, so
/// device threads can use it.
#[derive(Clone)]
struct DeviceTrouble {
    events: Option<mpsc::Sender<Event>>,
    call: CallId,
}

impl DeviceTrouble {
    fn report(&self, message: &str) {
        if let Some(events) = &self.events {
            let _ = events.try_send(Event::CallDeviceFailed {
                call: self.call.clone(),
                message: message.into(),
            });
        }
    }
}

const MICROPHONE_FAILED: &str = "The microphone didn't open, so the other side can't hear you";
const SPEAKER_FAILED: &str = "No speaker opened, so you can't hear the other side";

/// Opens the chosen microphone, reading the choice once the slot is marked
/// opening, so one made meanwhile is never lost. A failure goes to the app.
fn open_microphone(
    open: &MicrophoneOpener,
    slot: &MicSlot,
    echo: &EchoReference,
    chosen: &Arc<Mutex<DeviceChoice>>,
    trouble: DeviceTrouble,
) {
    let (open, echo, chosen) = (open.clone(), echo.clone(), chosen.clone());
    slot.ensure_open(move || {
        let name = lock(&chosen).get(DeviceKind::Microphone);
        let opened = open(echo, name);
        if opened.is_err() {
            trouble.report(MICROPHONE_FAILED);
        }
        opened
    });
}

/// Opens the camera with the given name (or the default) on a call's
/// clock, writing the self-view as it goes. Blocks, possibly for as long
/// as the system's permission prompt.
type CameraOpener = Arc<
    dyn Fn(Option<String>, Arc<VideoClock>, LatestPicture) -> Result<CameraSource, String>
        + Send
        + Sync,
>;

/// Names the camera that opening the given choice would open (the chosen
/// one while it is there, else the default), or `None` with no camera.
/// Blocks.
type CameraResolver = Arc<dyn Fn(Option<&str>) -> Option<String> + Send + Sync>;

/// Opens the microphone with the given name (or the default), feeding the
/// echo canceller from `EchoReference`. Blocks.
type MicrophoneOpener =
    Arc<dyn Fn(EchoReference, Option<String>) -> Result<AnyMicrophone, String> + Send + Sync>;
/// Opens the speaker with the given name (or the default), recording what
/// it plays into `EchoReference`. Blocks.
type SpeakerOpener =
    Arc<dyn Fn(EchoReference, Option<String>) -> Result<Box<dyn LiveSink>, String> + Send + Sync>;

/// The devices a call opens, each by the name the user chose.
#[derive(Clone)]
struct Devices {
    microphone: MicrophoneOpener,
    speaker: SpeakerOpener,
    camera: CameraOpener,
    resolve_camera: CameraResolver,
}

impl Devices {
    fn system() -> Self {
        Self {
            microphone: Arc::new(|echo, name| {
                Microphone::open(echo, name)
                    .map(|m| Box::new(m) as AnyMicrophone)
                    .map_err(|e| e.to_string())
            }),
            speaker: Arc::new(|echo, name| {
                Speaker::open(echo, name)
                    .map(|s| Box::new(s) as Box<dyn LiveSink>)
                    .map_err(|e| e.to_string())
            }),
            camera: Arc::new(|name, clock, preview| {
                CameraSource::open(name, clock, Some(preview)).map_err(|e| e.to_string())
            }),
            resolve_camera: Arc::new(camera_in_use),
        }
    }
}

/// Opens of a camera chosen mid-call, and the wait between them.
const CAMERA_REOPEN_TRIES: u32 = 4;
const CAMERA_REOPEN_WAIT: Duration = Duration::from_millis(250);

impl Active {
    /// Our answer to the far end's `offer`, on the transports we already
    /// have.
    fn answer_to(&self, offer: &str) -> Result<String, String> {
        let fingerprint = self.dtls.fingerprint();
        let local_dtls = |running: Option<&RemoteSummary>| {
            (running.map(RemoteSummary::mode) != Some(sdp::KeyKind::Sdes)).then(|| sdp::LocalDtls {
                fingerprint,
                role: running.and_then(RemoteSummary::dtls_role),
            })
        };
        let local_sdes = |running: Option<&RemoteSummary>, line| {
            (running.map(RemoteSummary::mode) != Some(sdp::KeyKind::Dtls)).then_some(line)
        };
        let video = self
            .video
            .as_ref()
            .filter(|_| !self.video_dropped)
            .map(|v| sdp::LocalMedia {
                port: v.port,
                ufrag: &v.ice.ufrag,
                pwd: &v.ice.pwd,
                crypto_line: local_sdes(self.remote_video.as_ref(), v.crypto_line.as_str()),
                dtls: local_dtls(self.remote_video.as_ref()),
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
                    crypto_line: local_sdes(self.remote.as_ref(), self.audio_crypto.as_str()),
                    dtls: local_dtls(self.remote.as_ref()),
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

/// Our attachment to a ringing call. Attaches go one at a time, so ringing
/// and answering share one made as the same participant. Declining, the
/// caller hanging up, or another device answering abandons it at once,
/// without waiting for an attach under way: that attach releases its own
/// leg when it lands.
#[derive(Default)]
pub(crate) struct Attachment {
    attaching: tokio::sync::Mutex<()>,
    state: Mutex<AttachState>,
}

#[derive(Default)]
struct AttachState {
    /// How to let go of a leg attached from now on, once abandoned.
    abandoned: Option<Release>,
    attached: Option<Held>,
}

/// An attached leg, with the participant id it was attached as and how to
/// leave the conversation it joined.
#[derive(Clone)]
struct Held {
    call: AttachedCall,
    participant_id: String,
    leave: Option<Leave>,
}

/// How to let go of an attached leg nobody will answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Release {
    /// Turn the leg down: the call was declined, or its caller hung up.
    Reject,
    /// Leave the joined conversation: the leg is no longer ours to turn
    /// down, as another device answered or we joined again as another
    /// participant, and rejecting it could end the call.
    Leave,
}

impl Attachment {
    /// Nobody attaches from now on. Hands back the leg already attached,
    /// for the caller to let go of as `release` says.
    fn abandon(&self, release: Release) -> Option<Held> {
        let mut state = lock(&self.state);
        state.abandoned.get_or_insert(release);
        state.attached.take()
    }

    fn is_abandoned(&self) -> bool {
        lock(&self.state).abandoned.is_some()
    }
}

type AttachSlot = Arc<Attachment>;

/// How to tell the caller this endpoint rings.
pub(crate) enum Ringing {
    /// Through the ring's own `progress` link.
    Progress(Url),
    /// Attach first, as the web client does, then through the `progress`
    /// link the attach answer gives, else the ring's.
    Attach {
        offer: Box<IncomingOffer>,
        slot: AttachSlot,
    },
}

struct RingingCall {
    call_id: String,
    offer: Option<IncomingOffer>,
    rang: bool,
    /// The caller was told this endpoint rings.
    progress_sent: bool,
    attached: AttachSlot,
    /// The user answered it here.
    answering: bool,
    /// Us as this call's participant, once a request about it was made.
    caller: Option<Caller>,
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
                    progress_sent: false,
                    attached: AttachSlot::default(),
                    answering: false,
                    caller: None,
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

    /// How to tell the caller `call_id` rings, once per call: the first ask
    /// gets it, later ones `None`, so the caller hears "ringing" once. A
    /// ring that can be attached to is attached to first.
    pub(crate) fn ringing_once(&mut self, call_id: &str, now: Instant) -> Option<Ringing> {
        self.expire(now);
        let entry = self.entries.iter_mut().find(|e| e.call_id == call_id)?;
        if entry.progress_sent {
            return None;
        }
        let offer = entry.offer.as_ref()?;
        let ringing = if offer.sdp_offer.is_none() && offer.links.attach.is_some() {
            Ringing::Attach {
                offer: Box::new(offer.clone()),
                slot: entry.attached.clone(),
            }
        } else {
            Ringing::Progress(offer.links.progress.clone()?)
        };
        entry.progress_sent = true;
        Some(ringing)
    }

    pub(crate) fn mark_answering(&mut self, call_id: &str, now: Instant) {
        self.expire(now);
        if let Some(entry) = self.entries.iter_mut().find(|e| e.call_id == call_id) {
            entry.answering = true;
        }
    }

    fn answering(&mut self, call_id: &str, now: Instant) -> bool {
        self.expire(now);
        self.entries
            .iter()
            .any(|e| e.call_id == call_id && e.answering)
    }

    /// Where ringing `call_id`'s attachment is kept.
    fn attach_slot(&mut self, call_id: &str, now: Instant) -> Option<AttachSlot> {
        self.expire(now);
        self.entries
            .iter()
            .find(|e| e.call_id == call_id)
            .map(|e| e.attached.clone())
    }

    /// Us as the participant of ringing call `call_id`: the one made for
    /// its first request, or a new one from `make` kept for the next. It
    /// takes the participant id the latest ring named, when it named one,
    /// and the call id as its chain id, as the web client does.
    pub(crate) fn caller(
        &mut self,
        call_id: &str,
        now: Instant,
        make: impl FnOnce() -> Caller,
    ) -> Caller {
        self.expire(now);
        let Some(entry) = self.entries.iter_mut().find(|e| e.call_id == call_id) else {
            return make();
        };
        let named = entry.offer.as_ref().and_then(|o| o.participant_id.clone());
        let caller = entry.caller.get_or_insert_with(|| Caller {
            chain_id: call_id.to_string(),
            ..make()
        });
        if let Some(id) = named {
            caller.participant_id = id;
        }
        caller.clone()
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
    leave: Option<Leave>,
    /// A placed call the callee never answered.
    cancelled: bool,
    /// Try the leg's `end` before leaving.
    end_first: bool,
    /// The call's chain id.
    chain: String,
}

/// One way to tell Teams a call is over.
#[derive(Debug)]
enum Goodbye {
    /// Leave the conversation, as the web client ends calls; `true` calls
    /// off a placed call nobody answered (487).
    Leave(Leave, bool),
    /// Hang up through the leg's `end` link.
    End(Url),
    /// Turn down the leg of a call we were answering.
    Reject(Url),
}

impl Farewell {
    /// The ways to try, in order, until one works: leave first (the leg's
    /// `end` first when `end_first`), and the reject link only without an
    /// `end`.
    fn goodbyes(self) -> Vec<Goodbye> {
        let mut ways = Vec::new();
        let leave = self
            .leave
            .map(|leave| Goodbye::Leave(leave, self.cancelled));
        let leg = match (self.end, self.reject) {
            (Some(end), _) => Some(Goodbye::End(end)),
            (None, Some(reject)) => Some(Goodbye::Reject(reject)),
            (None, None) => None,
        };
        if self.end_first {
            ways.extend(leg);
            ways.extend(leave);
        } else {
            ways.extend(leave);
            ways.extend(leg);
        }
        ways
    }
}

/// An offer Teams sent before we accepted, answered with an SDP answer.
struct InlineOffer {
    sdp: String,
    media_answer: Option<Url>,
    acceptance: Option<Url>,
    video: bool,
    end: Option<Url>,
    reject: Option<Url>,
    leave: Option<Leave>,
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

/// What a call's keys come from: SDES lines, and the DTLS certificate
/// offered next to them.
struct CryptoLines {
    audio: String,
    video: Option<String>,
    dtls: Arc<DtlsIdentity>,
}

/// A fresh certificate for one call's DTLS.
fn call_identity() -> Result<Arc<DtlsIdentity>, ChatError> {
    DtlsIdentity::generate()
        .map(Arc::new)
        .map_err(|e| other(e.to_string()))
}

impl Gathered {
    /// An offer on these transports, with the SDES lines and the DTLS
    /// certificate it carries; its `a=setup` says `setup`.
    fn offer(&self, setup: Setup) -> Result<(String, CryptoLines), ChatError> {
        let identity = call_identity()?;
        let dtls = Some(sdp::OfferDtls {
            fingerprint: identity.fingerprint(),
            setup,
        });
        Ok(match &self.video {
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
                    dtls,
                });
                (
                    offer.sdp,
                    CryptoLines {
                        audio: offer.audio_crypto_line,
                        video: Some(offer.video_crypto_line),
                        dtls: identity.clone(),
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
                    dtls,
                );
                (
                    offer.sdp,
                    CryptoLines {
                        audio: offer.crypto_line,
                        video: None,
                        dtls: identity.clone(),
                    },
                )
            }
        })
    }

    /// Fresh keys for answering an offer.
    fn answer_crypto(&self) -> Result<CryptoLines, ChatError> {
        Ok(CryptoLines {
            audio: sdp::generate_crypto_line(),
            video: self.video.as_ref().map(|_| sdp::generate_crypto_line()),
            dtls: call_identity()?,
        })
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
                    camera_ticket: Arc::default(),
                    camera_wanted: false,
                    camera_in_use: None,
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
            dtls: crypto.dtls,
            audio_candidates: self.candidates,
            direction,
            end: None,
            reject: None,
            leave: None,
            caller: None,
            on_acceptance: None,
            accepted_early: false,
            joining: None,
            acceptance_reply: None,
            end_first: false,
            answers: AnswerQueue::default(),
            generation: 0,
            pending_offer: None,
            restart: None,
            connecting: None,
            remote: None,
            media: None,
            muted: false,
            microphone: MicSlot::default(),
            speaker: SpeakerSlot::default(),
            echo: EchoReference::default(),
            heard: Arc::new(AtomicU64::new(0)),
            video,
            video_up: false,
            audio_ssrc: self.audio_ssrc,
            remote_video: None,
            controlling: direction == Direction::Placed,
            keep_alive: None,
            audio_watch: None,
            video_watch: None,
            video_dropped: false,
        })
    }
}

/// Opens the media sockets and finds our candidates: host, and the public
/// address when Teams' TURN service answers STUN.
async fn gather(
    calls: &TeamsCalls,
    with_video: bool,
    bind_ip: IpAddr,
) -> Result<Gathered, ChatError> {
    let socket = UdpSocket::bind((bind_ip, 0))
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
        let (socket, candidates) = open_video_socket(bind_ip).await?;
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
    devices: Devices,
    /// Where media sockets listen; every interface outside tests.
    media_ip: IpAddr,
    /// Whether calls offer and take video.
    video: bool,
    answer_timeout: Duration,
    /// How often an active call's keep-alive goes, in place of what the
    /// leg asked for; only tests set it.
    keep_alive_every: Option<Duration>,
    camera_opening: tokio::sync::Mutex<()>,
    /// Shared with device opens in flight, which read it once they are
    /// marked as opening, so a choice made meanwhile is never lost.
    chosen: Arc<Mutex<DeviceChoice>>,
}

impl Default for CallControl {
    fn default() -> Self {
        Self::with_devices(Devices::system())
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
    /// Another camera was chosen while one runs: which one runs, by the
    /// name [`CameraResolver`] gave when it opened.
    Restart {
        generation: u64,
        clock: Arc<VideoClock>,
        self_view: LatestPicture,
        running: Option<String>,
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
    fn with_devices(devices: Devices) -> Self {
        Self {
            active: Mutex::default(),
            events: Mutex::default(),
            calls: Mutex::default(),
            offers: Mutex::default(),
            devices,
            media_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            video: offer_video(),
            answer_timeout: ANSWER_TIMEOUT,
            keep_alive_every: None,
            camera_opening: tokio::sync::Mutex::default(),
            chosen: Arc::default(),
        }
    }

    fn trouble(&self, call: &CallId) -> DeviceTrouble {
        DeviceTrouble {
            events: lock(&self.events).clone(),
            call: call.clone(),
        }
    }

    fn device(&self, kind: DeviceKind) -> Option<String> {
        lock(&self.chosen).get(kind)
    }

    /// Every device the system lists, read on a blocking thread.
    pub(crate) async fn list_devices(&self) -> Result<CallDevices, ChatError> {
        tokio::task::spawn_blocking(list_devices)
            .await
            .map_err(|_| other("device listing failed"))
    }

    /// Uses the device called `name` (`None`: the default) for `kind` from
    /// now on. In a running call only that device is reopened: the
    /// microphone if it was opened, the speaker once media started, the
    /// camera if it is on.
    pub(crate) async fn set_device(
        &self,
        kind: DeviceKind,
        name: Option<String>,
    ) -> Result<(), ChatError> {
        let previous = {
            let mut devices = lock(&self.chosen);
            let previous = devices.get(kind);
            devices.set(kind, name.clone());
            previous
        };
        tracing::debug!(
            device = kind.label(),
            default = name.is_none(),
            "call: device chosen"
        );
        let switched = self.reopen_device(kind).await;
        if switched.is_err() {
            let mut devices = lock(&self.chosen);
            if devices.get(kind) == name {
                devices.set(kind, previous);
            }
        }
        switched
    }

    /// Reopens the device of `kind` in a running call on the current
    /// choice; see [`CallControl::set_device`].
    async fn reopen_device(&self, kind: DeviceKind) -> Result<(), ChatError> {
        match kind {
            DeviceKind::Microphone => {
                let answer = lock(&self.active).as_ref().and_then(|active| {
                    let echo = active.echo.clone();
                    let (open, chosen) = (self.devices.microphone.clone(), self.chosen.clone());
                    active.microphone.reopen(move || {
                        let name = lock(&chosen).get(DeviceKind::Microphone);
                        open(echo, name)
                    })
                });
                match answer {
                    Some(answer) => answer
                        .await
                        .map_err(|_| other("microphone thread failed"))?
                        .map_err(|e| other(format!("that microphone didn't open: {e}"))),
                    None => Ok(()),
                }
            }
            DeviceKind::Speaker => {
                let running = lock(&self.active)
                    .as_ref()
                    .filter(|a| a.speaker.started())
                    .map(|a| (a.speaker.clone(), a.echo.clone()));
                match running {
                    Some((slot, echo)) => {
                        open_speaker(&self.devices.speaker, &slot, &echo, &self.chosen)
                            .await
                            .map_err(|e| other(format!("that speaker didn't open: {e}")))
                    }
                    None => Ok(()),
                }
            }
            DeviceKind::Camera => {
                let on = lock(&self.active)
                    .as_ref()
                    .filter(|a| a.video.as_ref().is_some_and(|v| v.camera_wanted))
                    .map(|a| a.id.clone());
                match on {
                    Some(id) => self.switch_camera(&id, true, true).await,
                    None => Ok(()),
                }
            }
        }
    }

    #[cfg(test)]
    fn with_camera(camera: CameraOpener, resolve_camera: CameraResolver) -> Self {
        Self::with_devices(Devices {
            camera,
            resolve_camera,
            ..Devices::system()
        })
    }

    /// Whether calls offer and take video.
    pub(crate) fn offers_video(&self) -> bool {
        self.video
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
        let gathered = gather(&calls, self.video && !tone, self.media_ip).await?;
        let (offer_sdp, crypto) = gathered.offer(PLACING_SETUP)?;
        let id = CallId(random_uuid());
        let callee_name = with.clone();
        let mut active = gathered.into_active(
            id.clone(),
            with,
            tone,
            Stage::Ringing,
            Direction::Placed,
            crypto,
        )?;
        let caller = calls.caller();
        active.caller = Some(caller.clone());
        active.acceptance_reply = Some(client.acceptance_reply.clone());
        self.install(active)?;
        client
            .acceptance_reply
            .expect(acceptance_acknowledgement_body(&Callbacks::new(&session)));
        tracing::debug!(
            sound_test = tone,
            video = self.video && !tone,
            "call: placing"
        );
        let placed = match calls
            .place_call(&caller, &session, &callee, &callee_name, &offer_sdp)
            .await
        {
            Ok(placed) => placed,
            Err(e) => {
                tracing::warn!(error = %kind(&e), "call: placing failed");
                self.discard(&id);
                return Err(e.into());
            }
        };
        let leave = placed
            .leave
            .clone()
            .map(|url| Leave::new(url, &caller, &Callbacks::new(&session)));
        if leave.is_none() {
            tracing::debug!("call: no leave link; a hang-up before the answer stays local");
        }
        let on_acceptance = OnAcceptance {
            add: callee.added_once_accepted().then(|| callee.clone()),
            placed,
            session: session.clone(),
        };
        let (hung_up_meanwhile, accepted_early) = {
            let mut active = lock(&self.active);
            match active.as_mut().filter(|a| a.id == id) {
                Some(active) if active.accepted_early => {
                    active.leave.clone_from(&leave);
                    (false, Some(on_acceptance))
                }
                Some(active) => {
                    active.leave.clone_from(&leave);
                    active.on_acceptance = Some(on_acceptance);
                    (false, None)
                }
                None => (true, None),
            }
        };
        if let Some(on_acceptance) = accepted_early {
            tracing::debug!("call: Teams accepted while placing");
            self.join_accepted(client, &id, on_acceptance);
        }
        if hung_up_meanwhile {
            tracing::debug!("call: hung up while placing; calling it off");
            if let Some(leave) = &leave
                && let Err(e) = calls.leave(leave, true).await
            {
                tracing::debug!(error = %kind(&e), "call: calling off failed");
            }
            return Err(other("the call was hung up"));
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
        if active.as_ref().is_some_and(|a| &a.id == id)
            && let Some(gone) = active.take()
        {
            let tasks = [
                gone.keep_alive,
                gone.audio_watch,
                gone.video_watch,
                gone.joining,
            ];
            for task in tasks.into_iter().flatten() {
                task.abort();
            }
            if let Some(reply) = &gone.acceptance_reply {
                reply.clear();
            }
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

    /// Tells the caller this endpoint rings, once per call, when Snak can
    /// answer it: not a group call, and no call already running. A ring in
    /// the web client's shape is attached to first, as the web client does,
    /// and the answer reuses that attachment. Failing only costs the
    /// caller's "ringing" hint, so it is logged and otherwise ignored.
    pub(crate) fn tell_caller_ringing(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        session: Option<PushSession>,
        call_id: &str,
    ) {
        let Some(session) = session else {
            tracing::debug!("call: not connected to push; ringing not reported");
            return;
        };
        let Ok(calls) = self.teams_calls(client) else {
            return;
        };
        let Some((ringing, caller)) = self.ringing_report(call_id, || calls.caller()) else {
            return;
        };
        let control = self.clone();
        let call_id = call_id.to_string();
        tokio::spawn(async move {
            let caller = lock(&control.offers).caller(&call_id, Instant::now(), || caller);
            let (link, slot) = match ringing {
                Ringing::Progress(link) => (Some(link), None),
                Ringing::Attach { offer, slot } => {
                    match attach_once(&calls, &caller, &session, &offer, &slot).await {
                        Ok(Some(attached)) => (
                            attached.progress.or_else(|| offer.links.progress.clone()),
                            Some(slot),
                        ),
                        Ok(None) => {
                            tracing::debug!("call: stopped ringing before it was attached");
                            return;
                        }
                        Err(e) => {
                            tracing::debug!(error = %kind(&e), "call: attaching while ringing failed");
                            (offer.links.progress.clone(), Some(slot))
                        }
                    }
                }
            };
            let Some(link) = link else {
                tracing::debug!("call: no progress link; ringing not reported");
                return;
            };
            let gone = lock(&control.offers)
                .peek(&call_id, Instant::now())
                .is_none();
            if gone || slot.is_some_and(|s| s.is_abandoned()) {
                tracing::debug!("call: stopped ringing; ringing not reported");
                return;
            }
            match calls.ringing(&caller, &session, &link).await {
                Ok(()) => tracing::debug!("call: told the caller it rings here"),
                Err(e) => tracing::debug!(error = %kind(&e), "call: ringing not reported"),
            }
        });
    }

    /// Where and as whom to report that `call_id` rings, once, and only for
    /// a call Snak can answer: one-on-one, with no call already running.
    fn ringing_report(
        &self,
        call_id: &str,
        make: impl FnOnce() -> Caller,
    ) -> Option<(Ringing, Caller)> {
        if lock(&self.active).is_some() {
            tracing::debug!("call: busy; ringing not reported");
            return None;
        }
        let mut offers = lock(&self.offers);
        let now = Instant::now();
        if offers.peek(call_id, now).is_none_or(|o| o.group) {
            return None;
        }
        let ringing = offers.ringing_once(call_id, now)?;
        Some((ringing, offers.caller(call_id, now, make)))
    }

    /// The chain id of call `id`'s requests: its caller's, else the call id.
    fn chain_of(&self, id: &CallId) -> String {
        lock(&self.active)
            .as_ref()
            .filter(|a| &a.id == id)
            .and_then(|a| a.caller.as_ref())
            .map_or_else(|| id.0.clone(), |caller| caller.chain_id.clone())
    }

    /// Keeps the active call `id` alive with Teams until it ends.
    fn keep_alive(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        id: &CallId,
        keep_alive: Option<KeepAlive>,
    ) {
        let Some(keep_alive) = keep_alive else {
            tracing::debug!("call: no call leg to keep alive");
            return;
        };
        let Ok(calls) = self.teams_calls(client) else {
            return;
        };
        let every = self.keep_alive_every.unwrap_or(keep_alive.every);
        tracing::debug!(every_secs = every.as_secs(), "call: keep-alive scheduled");
        let chain = self.chain_of(id);
        self.spawn_keep_alive(id, every, move || {
            let (calls, keep_alive, chain) = (calls.clone(), keep_alive.clone(), chain.clone());
            async move { calls.keep_alive(&keep_alive, &chain).await }
        });
    }

    /// Runs `send` every `every` while `id` is the active call, until it
    /// ends or the leg is gone. The task's handle lives on the call, so
    /// ending the call stops it.
    fn spawn_keep_alive<S, F>(self: &Arc<Self>, id: &CallId, every: Duration, send: S)
    where
        S: Fn() -> F + Send + 'static,
        F: Future<Output = Result<(), CoreError>> + Send,
    {
        let control = self.clone();
        let call = id.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let current = lock(&control.active).as_ref().is_some_and(|a| a.id == call);
                if !current {
                    return;
                }
                let result = send().await;
                match &result {
                    Ok(()) => tracing::debug!("call: keep-alive sent"),
                    Err(e) => tracing::warn!(error = %kind(e), "call: keep-alive failed"),
                }
                if !keep_alive_goes_on(&result) {
                    tracing::debug!("call: the call leg is gone; keep-alive stopped");
                    return;
                }
            }
        });
        let mut active = lock(&self.active);
        match active.as_mut().filter(|a| &a.id == id) {
            Some(active) => {
                if let Some(previous) = active.keep_alive.replace(task.abort_handle()) {
                    previous.abort();
                }
            }
            None => task.abort(),
        }
    }

    /// A call stopped ringing here. If it ended while Snak was answering
    /// it, that call is over too. A leg attached while it rang is let go of:
    /// turned down when the caller hung up, left when another device
    /// answered a call Snak wasn't answering. When Snak was answering,
    /// "answered elsewhere" may be Teams confirming that very answer, so
    /// the leg is kept. The call ends here at once, before the next push is
    /// read; telling Teams runs in the background.
    pub(crate) fn on_call_stopped(self: &Arc<Self>, call_id: &str, reason: CallStopReason) {
        let ended = reason == CallStopReason::Ended;
        let (slot, answering) = {
            let mut offers = lock(&self.offers);
            let now = Instant::now();
            let found = (
                offers.attach_slot(call_id, now),
                offers.answering(call_id, now),
            );
            offers.stop(call_id, ended, now);
            found
        };
        let ours = lock(&self.active)
            .as_ref()
            .is_some_and(|a| a.id.0 == call_id);
        let release = if ended {
            Some(Release::Reject)
        } else {
            (!answering && !ours).then_some(Release::Leave)
        };
        let held = slot
            .zip(release)
            .and_then(|(slot, release)| slot.abandon(release).zip(Some(release)));
        if ours && ended {
            tracing::debug!("call: ended by the caller");
            let id = CallId(call_id.to_string());
            if let Some(ended) = self.take_call(&id) {
                let control = self.clone();
                tokio::spawn(async move { control.wind_down(&id, ended).await });
            }
            return;
        }
        let calls = lock(&self.calls).clone();
        if let (Some((held, release)), Some(calls)) = (held, calls) {
            let chain = call_id.to_string();
            tokio::spawn(async move { let_go(&calls, &held, release, &chain).await });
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
        let caller = {
            let mut offers = lock(&self.offers);
            offers.mark_answering(&call.0, Instant::now());
            offers.caller(&call.0, Instant::now(), || calls.caller())
        };
        let mut reject = offer.links.reject.clone();
        let result = self
            .answer_offer(
                client,
                &session,
                call,
                &calls,
                &offer,
                (&caller, &mut reject),
            )
            .await;
        lock(&self.offers).forget(&call.0);
        if result.is_err() && !self.stopped_meanwhile(call) {
            match reject {
                Some(reject) => match calls.reject(&reject, &caller.chain_id).await {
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
        (caller, reject): (&Caller, &mut Option<Url>),
    ) -> Result<(), ChatError> {
        let callbacks = Callbacks::new(session);
        let leave_for =
            |link: Option<&Url>| link.map(|url| Leave::new(url.clone(), caller, &callbacks));
        let route = match offer.sdp_offer.clone() {
            Some(sdp) => Route::Inline(InlineOffer {
                sdp,
                media_answer: offer.links.media_answer.clone(),
                acceptance: offer.links.acceptance.clone(),
                video: offer.video,
                end: offer.links.end.clone(),
                reject: offer.links.reject.clone(),
                leave: leave_for(None),
            }),
            None => {
                let slot = lock(&self.offers)
                    .attach_slot(&call.0, Instant::now())
                    .unwrap_or_default();
                let attached = attach_once(calls, caller, session, offer, &slot)
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %kind(&e), "call: attaching failed");
                        ChatError::from(e)
                    })?
                    .ok_or_else(|| other("this call stopped ringing"))?;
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
                        leave: leave_for(attached.leave.as_ref()),
                    }),
                    None => Route::Attached(attached),
                }
            }
        };
        match route {
            Route::Inline(inline) => {
                self.answer_inline(client, call, calls, caller, inline)
                    .await
            }
            Route::Attached(attached) => {
                let leave = leave_for(attached.leave.as_ref());
                self.accept_attached(client, session, call, calls, &attached, (caller, leave))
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
        caller: &Caller,
        offer: InlineOffer,
    ) -> Result<(), ChatError> {
        let video_offered = offers_live_video(offer.video, &offer.sdp);
        let gathered = gather(calls, self.video && video_offered, self.media_ip).await?;
        let crypto = gathered.answer_crypto()?;
        let mut active = gathered.into_active(
            id.clone(),
            String::new(),
            false,
            Stage::Answering,
            Direction::Answered,
            crypto,
        )?;
        active.end = offer.end.clone();
        active.reject = offer.reject.clone();
        active.leave = offer.leave.clone();
        active.caller = Some(caller.clone());
        active.end_first = true;
        let answer = active
            .answer_to(&offer.sdp)
            .map_err(|e| other(format!("cannot answer this call: {e}")))?;
        let video = sdp::accepts_video(&answer);
        self.install(active)?;
        self.check_still_ringing(id)?;
        tracing::debug!(video, "call: answering an inline offer");
        let leg = match calls
            .answer(
                offer.media_answer.as_ref(),
                offer.acceptance.as_ref(),
                &answer,
                video,
                &caller.chain_id,
            )
            .await
        {
            Ok(leg) => {
                tracing::info!(
                    call_leg = leg.call_leg.is_some(),
                    keep_alive_interval = leg.keep_alive.is_some(),
                    "call: inline acceptance answered"
                );
                leg
            }
            Err(e) => {
                tracing::warn!(error = %kind(&e), "call: answering failed");
                self.discard(id);
                return Err(e.into());
            }
        };
        if let Some(active) = lock(&self.active).as_mut().filter(|a| &a.id == id)
            && active.end.is_none()
        {
            active.end = leg.end_url();
        }
        self.keep_alive(client, id, leg.keep_alive());
        self.check_still_ringing(id)?;
        let control = self.clone();
        let client = client.clone();
        let id = id.clone();
        tokio::spawn(async move {
            control
                .connect_or_hang_up(&client, &id, offer.sdp, FarSdp::Offer { current: None })
                .await;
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
        (caller, leave): (&Caller, Option<Leave>),
    ) -> Result<(), ChatError> {
        let gathered = gather(calls, self.video, self.media_ip).await?;
        let (offer_sdp, crypto) = gathered.offer(ACCEPTING_SETUP)?;
        let offer_sdp = if gathered.video.is_some() {
            offer_sdp
        } else {
            sdp::with_refused_video(&offer_sdp)
        };
        let mut active = gathered.into_active(
            id.clone(),
            String::new(),
            false,
            Stage::Ringing,
            Direction::Answered,
            crypto,
        )?;
        active.reject = attached.reject.clone();
        active.leave = leave;
        active.caller = Some(caller.clone());
        let video = active.video.is_some();
        self.install(active)?;
        self.check_still_ringing(id)?;
        self.report_mute_state(calls, session, id, caller, attached)
            .await;
        tracing::debug!(video, "call: accepting with our offer");
        match calls
            .accept_with_offer(caller, session, attached, &offer_sdp, video)
            .await
        {
            Ok(leg) => {
                if let Some(active) = lock(&self.active).as_mut().filter(|a| &a.id == id) {
                    active.end = leg.end_url();
                }
                self.keep_alive(client, id, leg.keep_alive());
                report_endpoint_metadata(calls, session, caller, attached).await;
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

    /// Tells the joined conversation our mute state before accepting, as
    /// the web client does. Best effort: the call goes on without it.
    async fn report_mute_state(
        &self,
        calls: &TeamsCalls,
        session: &PushSession,
        id: &CallId,
        caller: &Caller,
        attached: &AttachedCall,
    ) {
        let Some(url) = &attached.update_endpoint_state else {
            return;
        };
        let muted = lock(&self.active)
            .as_ref()
            .filter(|a| &a.id == id)
            .is_some_and(|a| a.muted);
        let report = calls.update_endpoint_state(caller, session, url, muted);
        match tokio::time::timeout(MUTE_REPORT_TIMEOUT, report).await {
            Ok(Ok(())) => tracing::debug!("call: mute state reported"),
            Ok(Err(e)) => tracing::debug!(error = %kind(&e), "call: mute state not reported"),
            Err(_) => tracing::debug!("call: mute state report timed out; accepting anyway"),
        }
    }

    /// Turns a ringing call down. Without a `reject` link, or when Teams
    /// refuses the rejection, it only stops ringing here.
    pub(crate) async fn decline(
        &self,
        client: &Arc<TeamsClient>,
        call: &CallId,
    ) -> Result<(), ChatError> {
        let (slot, offer) = {
            let mut offers = lock(&self.offers);
            let now = Instant::now();
            let found = (offers.attach_slot(&call.0, now), offers.take(&call.0, now));
            offers.stop(&call.0, true, now);
            found
        };
        let attached_reject = slot
            .and_then(|slot| slot.abandon(Release::Reject))
            .and_then(|held| held.call.reject);
        let Some(reject) = attached_reject.or_else(|| offer.and_then(|o| o.links.reject)) else {
            tracing::debug!("call: no reject link; declined here only");
            return Ok(());
        };
        let calls = self.teams_calls(client)?;
        match calls.reject(&reject, &call.0).await {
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
        let timeout = self.answer_timeout;
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let still_ringing = lock(&control.active)
                .as_ref()
                .is_some_and(|a| a.id == id && a.stage == Stage::Ringing);
            if still_ringing {
                tracing::warn!("call: the far end never connected; giving up");
                control.hang_up(&client, &id).await.ok();
            }
        });
    }

    /// A push for one of our callback paths. Its effect on the call is
    /// applied here, before the next push is read, so pushes act in the
    /// order Teams sent them; what waits on the network or on media runs
    /// in the background and finds the call ended if a later push ended it.
    pub(crate) fn on_signal(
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
        let (control, client) = (self.clone(), client.clone());
        match (next, signal) {
            (_, CallSignal::Other(keys)) => {
                tracing::debug!(?keys, "call: signal not acted on");
            }
            (Step::Ignore, _) => tracing::debug!(?stage, "call: signal ignored"),
            (Step::Connect, CallSignal::Accepted(acceptance)) => {
                tracing::debug!("call: accepted");
                let on_acceptance =
                    lock(&self.active)
                        .as_mut()
                        .filter(|a| a.id == id)
                        .and_then(|active| {
                            active.end = acceptance.end_url();
                            let then = active.on_acceptance.take();
                            if then.is_none() && active.direction == Direction::Placed {
                                active.accepted_early = true;
                            }
                            then
                        });
                if let Some(on_acceptance) = on_acceptance {
                    self.join_accepted(&client, &id, on_acceptance);
                }
                let Some(answer) = acceptance.sdp_answer.clone() else {
                    tracing::warn!("call: connecting failed: acceptance carried no SDP answer");
                    tokio::spawn(async move { control.hang_up(&client, &id).await.ok() });
                    return;
                };
                self.keep_alive(&client, &id, acceptance.keep_alive());
                tokio::spawn(async move {
                    control
                        .connect_or_hang_up(&client, &id, answer, FarSdp::Answer)
                        .await;
                });
            }
            (step @ (Step::Connect | Step::Renegotiate), CallSignal::Negotiation(negotiation)) => {
                tracing::debug!(?step, "call: the far end sent its media");
                let Some(ticket) = self.queue_offer(&id) else {
                    return;
                };
                tokio::spawn(async move {
                    let give_up = control
                        .negotiate_queued(
                            Some(&client),
                            &id,
                            step,
                            &negotiation.sdp_offer,
                            ticket,
                            || {
                                control.answer_negotiation(
                                    &client,
                                    session.as_ref(),
                                    &id,
                                    &negotiation,
                                )
                            },
                        )
                        .await;
                    if let Some(e) = give_up {
                        tracing::warn!(error = %e, "call: lost the far end's media");
                        control.hang_up(&client, &id).await.ok();
                    }
                });
            }
            (_, CallSignal::Rejected(end) | CallSignal::Ended(end)) => {
                tracing::debug!(
                    code = end.code,
                    sub_code = end.sub_code,
                    "call: ended by Teams"
                );
                if let Some(ended) = self.take_call(&id) {
                    tokio::spawn(async move { control.wind_down(&id, ended).await });
                }
            }
            (step, _) => tracing::debug!(?step, "call: signal does not fit the call"),
        }
    }

    /// [`Self::queue_offer`] then [`Self::negotiate_queued`], for an offer
    /// whose place among the call's offers is now.
    #[cfg(test)]
    async fn negotiate<A, F>(
        self: &Arc<Self>,
        client: Option<&Arc<TeamsClient>>,
        id: &CallId,
        step: Step,
        offer: &str,
        answer: A,
    ) -> Option<String>
    where
        A: FnOnce() -> F,
        F: Future<Output = Result<(), String>>,
    {
        let ticket = self.queue_offer(id)?;
        self.negotiate_queued(client, id, step, offer, ticket, answer)
            .await
    }

    /// Gives the far end's newest offer its generation and its place among
    /// our answers, in the order offers come. Returns `None` when the call
    /// is gone.
    fn queue_offer(&self, id: &CallId) -> Option<OfferTicket> {
        let mut active = lock(&self.active);
        let active = active.as_mut().filter(|a| &a.id == id)?;
        let place = active.answers.queue();
        let generation = active.supersede();
        Some(OfferTicket { generation, place })
    }

    /// Answers the far end's media with `answer` and acts on it. A first
    /// offer connects the call. A renegotiation puts the far end's new key
    /// in as the answer goes out (the old one stays valid until the new one
    /// proves itself), then restarts ICE in the background when the far end
    /// moved. Answers go out in the order [`Self::queue_offer`] gave out
    /// tickets, one call's at a time; only the newest offer is applied, and
    /// its restart replaces any older one. Returns why the call should end,
    /// if it should; the caller hangs up.
    async fn negotiate_queued<A, F>(
        self: &Arc<Self>,
        client: Option<&Arc<TeamsClient>>,
        id: &CallId,
        step: Step,
        offer: &str,
        ticket: OfferTicket,
        answer: A,
    ) -> Option<String>
    where
        A: FnOnce() -> F,
        F: Future<Output = Result<(), String>>,
    {
        let OfferTicket { generation, place } = ticket;
        let turn = place.turn().await;
        if !lock(&self.active).as_ref().is_some_and(|a| &a.id == id) {
            return None;
        }
        if step == Step::Connect {
            let answered = post_in_time(answer()).await;
            turn.pass_on();
            if let Err(e) = answered {
                return Some(e);
            }
            let side = FarSdp::Offer { current: None };
            if let Err(e) = self.connect(client, id, offer, side).await {
                return Some(e);
            }
            self.apply_pending(client, id);
            return None;
        }
        let restarts = self.prepare_renegotiation(id, offer, generation);
        if let Err(e) = post_in_time(answer()).await {
            tracing::warn!(error = %e, "call: renegotiation not answered; following it anyway");
        }
        turn.pass_on();
        if let Some(restarts) = restarts {
            self.start_restarts(client.cloned(), id, generation, restarts);
        }
        None
    }

    /// Applies the newest offer that came while media was starting.
    fn apply_pending(self: &Arc<Self>, client: Option<&Arc<TeamsClient>>, id: &CallId) {
        let pending = lock(&self.active)
            .as_mut()
            .filter(|a| &a.id == id)
            .and_then(|a| a.pending_offer.take());
        let Some((offer, generation)) = pending else {
            return;
        };
        tracing::debug!("call: applying the far end's media that came while connecting");
        if let Some(restarts) = self.prepare_renegotiation(id, &offer, generation) {
            self.start_restarts(client.cloned(), id, generation, restarts);
        }
    }

    /// The part of renegotiation `generation` that can't wait: the far
    /// end's new key goes in now. Returns the ICE restarts left to do, or
    /// `None` when there are none, the offer is stale, or media isn't
    /// running yet (then the offer waits for it). Older restarts were
    /// already stopped by [`Self::supersede`] when the offer came.
    fn prepare_renegotiation(&self, id: &CallId, offer: &str, generation: u64) -> Option<Restarts> {
        let mut active = lock(&self.active);
        let active = active.as_mut().filter(|a| &a.id == id)?;
        let current = active.remote.as_ref().and_then(RemoteSummary::dtls_role);
        let running_mode = active.remote.as_ref().map(RemoteSummary::mode);
        let side = FarSdp::Offer { current };
        if RemoteMedia::from_sdp(offer, side, None).is_err() {
            tracing::debug!("call: renegotiation without usable audio");
            return None;
        }
        if generation != active.generation {
            tracing::debug!("call: a newer offer came meanwhile; this one is skipped");
            return None;
        }
        let Some(far) = active.media.as_ref().map(MediaSession::far_end) else {
            tracing::debug!("call: renegotiation before media runs; kept for then");
            active.pending_offer = Some((offer.to_string(), generation));
            return None;
        };
        let mut restarts = Restarts {
            far,
            jobs: Vec::new(),
            end: None,
        };
        let Ok(newer) = RemoteMedia::from_sdp(offer, side, running_mode) else {
            restarts.end = Some(KEYS_SWITCHED);
            return Some(restarts);
        };
        if let Some(running) = active.remote.as_mut() {
            let summary = RemoteSummary::of(&newer);
            let target = Target {
                newer: &summary,
                ice: &newer.ice,
                keys: &newer.keys,
                candidates: &newer.candidates,
            };
            let local = LocalSide {
                ice: &active.local_ice,
                controlling: active.controlling,
                key: &active.local_key,
                dtls: &active.dtls,
            };
            prepare_stream(&mut restarts, Stream::Audio, running, target, &local);
        }
        let has_video = restarts.far.has_video();
        let mut video_switched = false;
        if let (Some(running), Some(local), true) = (
            active.remote_video.as_mut(),
            active.video.as_ref(),
            has_video,
        ) {
            let current = running.dtls_role();
            let side = FarSdp::Offer { current };
            video_switched = RemoteVideo::from_sdp(offer, side, Some(running.mode())).is_none()
                && RemoteVideo::from_sdp(offer, side, None).is_some();
            match RemoteVideo::from_sdp(offer, side, Some(running.mode())) {
                _ if video_switched => {}
                Some(video) => {
                    let summary = RemoteSummary::new(&video.ice, &video.keys, &video.candidates);
                    let target = Target {
                        newer: &summary,
                        ice: &video.ice,
                        keys: &video.keys,
                        candidates: &video.candidates,
                    };
                    let local = LocalSide {
                        ice: &local.ice,
                        controlling: active.controlling,
                        key: &local.key,
                        dtls: &active.dtls,
                    };
                    prepare_stream(&mut restarts, Stream::Video, running, target, &local);
                }
                None => tracing::debug!("call: renegotiation has no usable video; video stays put"),
            }
        }
        if video_switched {
            active.drop_video(KEYS_SWITCHED);
        }
        (!restarts.is_empty()).then_some(restarts)
    }

    /// Runs renegotiation `generation`'s ICE restarts in the background. A
    /// newer offer or the end of the call aborts them. When audio's restart
    /// fails and the far end no longer lists the address we send to, the
    /// call ends (telling Teams when there is a `client`). New DTLS
    /// handshakes are watched by the call itself (see
    /// [`Self::watch_keys`]), as a newer offer stops this task.
    fn start_restarts(
        self: &Arc<Self>,
        client: Option<Arc<TeamsClient>>,
        id: &CallId,
        generation: u64,
        restarts: Restarts,
    ) {
        let control = self.clone();
        let call = id.clone();
        if let Some(kind) = restarts.end {
            tokio::spawn(async move {
                tracing::warn!(
                    kind,
                    "call: the far end switched between SDES and DTLS keys; ending the call"
                );
                control.end_lost_call(client.as_ref(), &call).await;
            });
            return;
        }
        let task = tokio::spawn(async move {
            for job in restarts.jobs {
                let stream = job.stream;
                tracing::info!(?stream, "call: the far end moved; restarting ICE");
                let restarted = match IceAgent::new(job.local_ice, job.remote_ice, job.controlling)
                {
                    Ok(agent) => restarts
                        .far
                        .restart_ice(stream, agent, &job.candidates)
                        .await
                        .is_ok(),
                    Err(_) => false,
                };
                let lost = {
                    let mut active = lock(&control.active);
                    let Some(active) = active
                        .as_mut()
                        .filter(|a| a.id == call && a.generation == generation)
                    else {
                        return;
                    };
                    let running = match stream {
                        Stream::Audio => active.remote.as_mut(),
                        Stream::Video => active.remote_video.as_mut(),
                    };
                    if restarted {
                        tracing::info!(?stream, "call: ICE restarted on the far end's new path");
                        if let Some(running) = running {
                            running.ice = job.newer.ice.clone();
                            running.candidates = job.newer.candidates.clone();
                        }
                        false
                    } else {
                        let lost = restarts
                            .far
                            .remote_addr(stream)
                            .is_ok_and(|addr| !job.newer.lists(addr));
                        tracing::warn!(
                            ?stream,
                            lost,
                            "call: ICE restart failed; keeping the current path"
                        );
                        if lost && stream == Stream::Audio {
                            active.restart.take();
                        }
                        lost
                    }
                };
                if lost && stream == Stream::Audio {
                    tracing::warn!("call: the far end moved out of reach; ending the call");
                    control.end_lost_call(client.as_ref(), &call).await;
                    return;
                }
            }
        });
        let mut active = lock(&self.active);
        match active
            .as_mut()
            .filter(|a| &a.id == id && a.generation == generation)
        {
            Some(active) => {
                if let Some(previous) = active.restart.replace(task.abort_handle()) {
                    previous.abort();
                }
            }
            None => task.abort(),
        }
    }

    /// Ends a call whose media can't go on, telling Teams when there is a
    /// `client`.
    async fn end_lost_call(&self, client: Option<&Arc<TeamsClient>>, id: &CallId) {
        match client {
            Some(client) => {
                self.hang_up(client, id).await.ok();
            }
            None => {
                self.finish(id).await;
            }
        }
    }

    /// Adds the callee a placed call still waits to add, then reports our
    /// endpoint's metadata, in the background as media connects. A callee
    /// that can't be added hangs the call up: nobody would ever join it.
    fn join_accepted(self: &Arc<Self>, client: &Arc<TeamsClient>, id: &CallId, then: OnAcceptance) {
        let (control, client, task_id) = (self.clone(), client.clone(), id.clone());
        let mut active = lock(&self.active);
        let Some(call) = active.as_mut().filter(|a| &a.id == id) else {
            return;
        };
        let task = tokio::spawn(async move {
            let id = task_id;
            let Ok(calls) = control.teams_calls(&client) else {
                return;
            };
            let Some(caller) = lock(&control.active)
                .as_ref()
                .filter(|a| a.id == id)
                .and_then(|a| a.caller.clone())
            else {
                return;
            };
            if let Some(callee) = &then.add {
                if let Err(e) = calls
                    .invite(&caller, &then.session, &then.placed, callee)
                    .await
                {
                    tracing::warn!(error = %kind(&e), "call: adding the callee failed");
                    if let Some(call) = lock(&control.active).as_mut().filter(|a| a.id == id) {
                        call.joining = None;
                    }
                    control.hang_up(&client, &id).await.ok();
                    return;
                }
                tracing::debug!("call: callee added");
            }
            let Some(url) = &then.placed.update_endpoint_metadata else {
                return;
            };
            if !lock(&control.active).as_ref().is_some_and(|a| a.id == id) {
                return;
            }
            if let Err(e) = calls
                .update_endpoint_metadata(&caller, &then.session, url)
                .await
            {
                tracing::debug!(error = %kind(&e), "call: reporting endpoint metadata failed");
            }
        });
        call.joining = Some(task.abort_handle());
    }

    /// Answers the far end's media with ours, unchanged.
    async fn answer_negotiation(
        &self,
        client: &Arc<TeamsClient>,
        session: Option<&PushSession>,
        id: &CallId,
        negotiation: &Negotiation,
    ) -> Result<(), String> {
        let (answer, caller) = {
            let active = lock(&self.active);
            let active = active
                .as_ref()
                .filter(|a| &a.id == id)
                .ok_or("call went away")?;
            (
                active.answer_to(&negotiation.sdp_offer)?,
                active.caller.clone(),
            )
        };
        let video = sdp::accepts_video(&answer);
        let link = negotiation
            .media_answer
            .as_ref()
            .ok_or("the far end's media came without a mediaAnswer link")?;
        let session = session.ok_or("not connected to Teams push")?;
        let calls = self.teams_calls(client).map_err(|e| e.to_string())?;
        let caller = caller.unwrap_or_else(|| calls.caller());
        calls
            .answer_negotiation(&caller, session, link, &answer, video)
            .await
            .map_err(|e| format!("answering the far end's media failed: {}", kind(&e)))?;
        tracing::debug!("call: answered the far end's media");
        Ok(())
    }

    async fn connect_or_hang_up(
        self: &Arc<Self>,
        client: &Arc<TeamsClient>,
        id: &CallId,
        remote_sdp: String,
        side: FarSdp,
    ) {
        match self.connect(Some(client), id, &remote_sdp, side).await {
            Ok(()) => self.apply_pending(Some(client), id),
            Err(e) => {
                tracing::warn!(error = %e, "call: connecting failed");
                self.hang_up(client, id).await.ok();
            }
        }
    }

    /// Runs ICE against the far end's `remote_sdp`, starts media, and
    /// calls the call connected once audio's keys are agreed, which for
    /// DTLS means its handshake is done.
    async fn connect(
        self: &Arc<Self>,
        client: Option<&Arc<TeamsClient>>,
        id: &CallId,
        remote_sdp: &str,
        side: FarSdp,
    ) -> Result<(), String> {
        let (control, client) = (self.clone(), client.cloned());
        let (call, remote_sdp) = (id.clone(), remote_sdp.to_string());
        let task = tokio::spawn(async move {
            control
                .connect_media(client.as_ref(), &call, &remote_sdp, side)
                .await
        });
        match lock(&self.active).as_mut().filter(|a| &a.id == id) {
            Some(active) => active.connecting = Some(task.abort_handle()),
            None => task.abort(),
        }
        match task.await {
            Ok(connected) => connected,
            Err(e) if e.is_cancelled() => Err("call went away".into()),
            Err(_) => Err("connecting media failed".into()),
        }
    }

    /// The work of [`Self::connect`], stopped wherever it is when the call
    /// ends.
    async fn connect_media(
        self: &Arc<Self>,
        client: Option<&Arc<TeamsClient>>,
        id: &CallId,
        remote_sdp: &str,
        side: FarSdp,
    ) -> Result<(), String> {
        let remote = RemoteMedia::from_sdp(remote_sdp, side, None)?;
        let (socket, local_ice, local_key, direction, dtls) = {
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
                active.dtls.clone(),
            )
        };
        let id = id.clone();
        let controlling = direction == Direction::Placed || remote.ice_lite;
        let keying = remote.keys.keying(&local_key, &dtls);
        tracing::debug!(
            candidates = remote.candidates.len(),
            controlling,
            ?keying,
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
        let (tone, heard, muted, microphone, speaker, echo, local_video, audio_ssrc) = {
            let active = lock(&self.active);
            let active = active
                .as_ref()
                .filter(|a| a.id == id)
                .ok_or("call went away")?;
            let local_video = active.video.as_ref().map(|v| LocalVideoParts {
                socket: v.socket.clone(),
                ice: v.ice.clone(),
                key: v.key.clone(),
                dtls: active.dtls.clone(),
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
                active.speaker.clone(),
                active.echo.clone(),
                local_video,
                active.audio_ssrc,
            )
        };
        let video = match local_video {
            Some(local) => connect_video(local, remote_sdp, side, controlling).await,
            None => None,
        };
        let video_up = video.is_some();
        let remote_video = RemoteVideo::from_sdp(remote_sdp, side, None)
            .filter(|_| video_up)
            .map(|v| RemoteSummary::new(&v.ice, &v.keys, &v.candidates));
        if open_speaker(&self.devices.speaker, &speaker, &echo, &self.chosen)
            .await
            .is_err()
        {
            self.trouble(&id).report(SPEAKER_FAILED);
        }
        if wants_microphone(Stage::Connecting, muted) {
            open_microphone(
                &self.devices.microphone,
                &microphone,
                &echo,
                &self.chosen,
                self.trouble(&id),
            );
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
                keying,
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
        let far = media.far_end();
        tokio::time::timeout(DTLS_TIMEOUT, far.secured(Stream::Audio))
            .await
            .map_err(|_| "the DTLS handshake took too long".to_string())?
            .map_err(|e| format!("the DTLS handshake failed: {e}"))?;

        let with = {
            let mut active = lock(&self.active);
            let Some(active) = active.as_mut().filter(|a| a.id == id) else {
                return Err("call went away".into());
            };
            active.video_up = video_up;
            active.remote_video = remote_video;
            active.controlling = controlling;
            active.install_media(
                media,
                &self.devices.microphone,
                &self.chosen,
                self.trouble(&id),
            );
            active.audio_watch = Some(self.watch_keys(client.cloned(), &id, &far, Stream::Audio));
            if video_up {
                active.video_watch =
                    Some(self.watch_keys(client.cloned(), &id, &far, Stream::Video));
            }
            active.with.clone()
        };
        self.emit(Event::CallConnected { call: id, with }).await;
        Ok(())
    }

    /// Watches `stream`'s keys for the rest of the call. When they are
    /// lost for good (a handshake failed, whichever renegotiation asked for
    /// it, or ran out of time), audio ends the call (telling Teams when
    /// there is a `client`) and video goes dark.
    fn watch_keys(
        self: &Arc<Self>,
        client: Option<Arc<TeamsClient>>,
        id: &CallId,
        far: &FarEnd,
        stream: Stream,
    ) -> tokio::task::AbortHandle {
        let (control, call, far) = (self.clone(), id.clone(), far.clone());
        tokio::spawn(async move {
            let reason = far.lost(stream).await;
            let watch = {
                let mut active = lock(&control.active);
                let Some(active) = active.as_mut().filter(|a| a.id == call) else {
                    return;
                };
                match stream {
                    Stream::Audio => active.audio_watch.take(),
                    Stream::Video => {
                        active.video_watch.take();
                        active.drop_video(DTLS_FAILED);
                        return;
                    }
                }
            };
            drop(watch);
            tracing::warn!(kind = DTLS_FAILED, error = %reason, "call: audio lost its keys; ending the call");
            control.end_lost_call(client.as_ref(), &call).await;
        })
        .abort_handle()
    }

    /// Stops media, logs how the call went, and tells the app it's over.
    /// Returns where Teams can be told.
    async fn finish(&self, id: &CallId) -> Option<Farewell> {
        let active = self.take_call(id)?;
        Some(self.wind_down(id, active).await)
    }

    /// Ends the call `id` here at once: nothing acts on it from now on.
    fn take_call(&self, id: &CallId) -> Option<Active> {
        let mut active = lock(&self.active);
        if !active.as_ref().is_some_and(|a| &a.id == id) {
            return None;
        }
        active.take()
    }

    /// The rest of [`Self::finish`] for a call [`Self::take_call`] took.
    async fn wind_down(&self, id: &CallId, active: Active) -> Farewell {
        if let Some(keep_alive) = &active.keep_alive {
            keep_alive.abort();
        }
        for task in [
            &active.audio_watch,
            &active.video_watch,
            &active.joining,
            &active.connecting,
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
        }
        if let Some(reply) = &active.acceptance_reply {
            reply.clear();
        }
        if let Some(restart) = &active.restart {
            restart.abort();
        }
        if let Some(video) = &active.video {
            video.camera_ticket.fetch_add(1, Ordering::Relaxed);
        }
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
        let chain = active
            .caller
            .as_ref()
            .map_or_else(|| id.0.clone(), |caller| caller.chain_id.clone());
        Farewell {
            chain,
            cancelled: active.direction == Direction::Placed && active.stage == Stage::Ringing,
            end_first: active.end_first,
            end: active.end,
            reject: active.reject,
            leave: active.leave,
        }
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
        let chain = farewell.chain.clone();
        let mut result = None;
        for goodbye in farewell.goodbyes() {
            let sent = match &goodbye {
                Goodbye::Leave(leave, cancelled) => {
                    tracing::debug!(cancelled, "call: leaving the conversation");
                    calls.leave(leave, *cancelled).await
                }
                Goodbye::End(end) => calls.hang_up(end, &chain).await,
                Goodbye::Reject(reject) => {
                    tracing::debug!("call: no end link; turning the leg down instead");
                    calls.reject(reject, &chain).await
                }
            };
            match sent {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::debug!(error = %kind(&e), "call: that goodbye failed; trying the next");
                    result = Some(e);
                }
            }
        }
        match result {
            None => {
                tracing::warn!("call: no way to tell Teams; dropped here only");
                Ok(())
            }
            Some(e) => {
                tracing::warn!(error = %kind(&e), "call: hang up failed");
                Err(e.into())
            }
        }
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
            open_microphone(
                &self.devices.microphone,
                &active.microphone,
                &active.echo,
                &self.chosen,
                self.trouble(id),
            );
        }
        Ok(())
    }

    /// Opens the camera into the call's video, or closes it. Only a call
    /// whose answer took video can carry it: adding video to a call that
    /// started without would need a new offer and answer (renegotiation),
    /// which Snak doesn't do.
    pub(crate) async fn set_camera(&self, id: &CallId, on: bool) -> Result<(), ChatError> {
        self.switch_camera(id, on, false).await
    }

    /// Turns the camera on or off; with `restart`, closes a running one
    /// and opens the chosen camera in its place, if it is meant to be on.
    async fn switch_camera(&self, id: &CallId, on: bool, restart: bool) -> Result<(), ChatError> {
        let step = {
            let mut active = lock(&self.active);
            let active = active
                .as_mut()
                .filter(|a| &a.id == id)
                .ok_or_else(|| other("no such call"))?;
            let (video_up, stage) = (active.video_up, active.stage);
            let Some(video) = active.video.as_mut() else {
                if restart {
                    return Ok(());
                }
                return Err(other(if self.video {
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
            if restart && !video.camera_wanted {
                return Ok(());
            }
            video.camera_generation += 1;
            video
                .camera_ticket
                .store(video.camera_generation, Ordering::Relaxed);
            video.camera_wanted = on;
            let running = video.camera.inspect(|c| !c.failed()).unwrap_or(false);
            if on && running && !restart {
                CameraStep::Done(None)
            } else if on && running {
                CameraStep::Restart {
                    generation: video.camera_generation,
                    clock: video.clock.clone(),
                    self_view: video.self_view.clone(),
                    running: video.camera_in_use.clone(),
                }
            } else if on {
                let gone = video.camera.replace(None);
                video.self_view.clear();
                video.camera_in_use = None;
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
                video.camera_in_use = None;
                CameraStep::Done(gone)
            }
        };
        match step {
            CameraStep::Done(gone) => {
                if let Some(gone) = gone {
                    log_camera(&gone);
                }
                Ok(())
            }
            CameraStep::Open {
                generation,
                clock,
                self_view,
            } => {
                self.open_camera_into(id, generation, clock, self_view, 1)
                    .await
            }
            CameraStep::Restart {
                generation,
                clock,
                self_view,
                running,
            } => {
                let resolve = self.devices.resolve_camera.clone();
                let name = self.device(DeviceKind::Camera);
                let wanted = tokio::task::spawn_blocking(move || resolve(name.as_deref()))
                    .await
                    .map_err(|_| other("camera thread failed"))?;
                if wanted.is_some() && wanted == running {
                    tracing::debug!("call: chosen camera is the one running; kept");
                    return Ok(());
                }
                let gone = {
                    let mut active = lock(&self.active);
                    match active
                        .as_mut()
                        .filter(|a| &a.id == id)
                        .and_then(|a| a.video.as_mut())
                        .filter(|v| v.camera_generation == generation)
                    {
                        Some(video) => {
                            video.self_view.clear();
                            video.camera_in_use = None;
                            video.camera.replace(None)
                        }
                        None => return Ok(()),
                    }
                };
                if let Some(gone) = gone {
                    log_camera(&gone);
                }
                self.open_camera_into(id, generation, clock, self_view, CAMERA_REOPEN_TRIES)
                    .await
            }
        }
    }

    /// Opens the chosen camera off the runtime and puts it in the call,
    /// unless the call ended or the user changed their mind meanwhile.
    /// Tries up to `tries` times: a camera just closed can stay busy until
    /// its last grab returns; stops trying once it is no longer wanted.
    /// One open at a time, so a camera turned on during a retry waits
    /// for it rather than fighting it for the device.
    async fn open_camera_into(
        &self,
        id: &CallId,
        generation: u64,
        clock: Arc<VideoClock>,
        self_view: LatestPicture,
        tries: u32,
    ) -> Result<(), ChatError> {
        let _one_at_a_time = self.camera_opening.lock().await;
        let Some(ticket) = lock(&self.active)
            .as_ref()
            .filter(|a| &a.id == id)
            .and_then(|a| a.video.as_ref())
            .map(|v| v.camera_ticket.clone())
            .filter(|t| t.load(Ordering::Relaxed) == generation)
        else {
            return Ok(());
        };
        let open = self.devices.camera.clone();
        let resolve = self.devices.resolve_camera.clone();
        let name = self.device(DeviceKind::Camera);
        let (in_use, opened) = tokio::task::spawn_blocking(move || {
            let in_use = resolve(name.as_deref());
            let mut opened = open(name.clone(), clock.clone(), self_view.clone());
            for _ in 1..tries {
                if opened.is_ok() {
                    break;
                }
                std::thread::sleep(CAMERA_REOPEN_WAIT);
                if ticket.load(Ordering::Relaxed) != generation {
                    break;
                }
                opened = open(name.clone(), clock.clone(), self_view.clone());
            }
            (in_use, opened)
        })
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
                (Some(video), Err(e)) => {
                    tracing::warn!("call: camera did not open");
                    video.camera_wanted = false;
                    return Err(other(e));
                }
                (Some(video), Ok(camera)) => {
                    current = true;
                    video.self_view.clear();
                    video.camera_in_use = in_use;
                    video.camera.replace(Some(camera))
                }
            }
        };
        drop(leftover);
        if ended {
            tracing::debug!("call: camera opened after the call ended; closed");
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

/// Which side of the exchange an SDP from the far end is, which decides
/// how its `a=setup` reads.
#[derive(Debug, Clone, Copy)]
enum FarSdp {
    /// An offer we answered; one that leaves the DTLS role open keeps
    /// `current`, as our answer did.
    Offer { current: Option<DtlsRole> },
    /// The answer to our offer.
    Answer,
}

impl FarSdp {
    fn exchange(self) -> sdp::Exchange {
        match self {
            Self::Offer { .. } => sdp::Exchange::Offer,
            Self::Answer => sdp::Exchange::Answer,
        }
    }
}

/// The far end's keys for one stream, as its SDP gives them.
#[derive(Debug, Clone)]
enum RemoteKeys {
    Sdes(SrtpKeyingMaterial),
    /// The far end's certificate fingerprint, and our handshake role.
    Dtls {
        fingerprint: Fingerprint,
        role: DtlsRole,
    },
}

impl RemoteKeys {
    /// The keys `offered` gives in `mode`, or, with no mode, SDES when it
    /// has a usable key, as our answers prefer it, else DTLS when it has a
    /// fingerprint Snak can check and a role follows. The same reading
    /// [`sdp::generate_sdp_answer_to`] makes, so media keys as the answer
    /// said.
    fn read(offered: &sdp::OfferedKeys, side: FarSdp, mode: Option<sdp::KeyKind>) -> Option<Self> {
        if mode != Some(sdp::KeyKind::Dtls)
            && let Some(key) = offered
                .crypto
                .as_deref()
                .and_then(|line| srtp::parse_crypto_line(line).ok())
        {
            return Some(Self::Sdes(key));
        }
        if mode == Some(sdp::KeyKind::Sdes) {
            return None;
        }
        let fingerprint = offered.fingerprint.clone()?;
        let role = match side {
            FarSdp::Offer { current } => DtlsRole::answering(offered.setup, current),
            FarSdp::Answer => DtlsRole::from_answer(offered.setup),
        }?;
        Some(Self::Dtls { fingerprint, role })
    }

    /// How the media session keys a stream with these and our side.
    fn keying(&self, local: &SrtpKeyingMaterial, identity: &Arc<DtlsIdentity>) -> Keying {
        match self {
            Self::Sdes(remote) => Keying::Sdes {
                local: local.clone(),
                remote: remote.clone(),
            },
            Self::Dtls { fingerprint, role } => Keying::Dtls(DtlsParams {
                identity: identity.clone(),
                remote_fingerprint: fingerprint.clone(),
                role: *role,
            }),
        }
    }
}

/// What the far end's SDP says about where and how to send.
struct RemoteMedia {
    ice: IceCredentials,
    keys: RemoteKeys,
    candidates: Vec<IceCandidate>,
    /// `a=ice-lite`: the far end never nominates, so we must.
    ice_lite: bool,
}

/// A stream's keys as the running session uses them: the SDES key, or the
/// far end's fingerprint and our DTLS role.
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeySummary {
    Sdes(Vec<u8>),
    Dtls(Vec<u8>, DtlsRole),
}

/// The far end's media as the running session uses it, to notice when a
/// renegotiation moves it.
#[derive(Clone, PartialEq, Eq)]
struct RemoteSummary {
    ice: (String, String),
    key: KeySummary,
    candidates: Vec<String>,
}

impl RemoteSummary {
    /// Whether the far end still lists `addr` among its UDP candidates.
    fn lists(&self, addr: SocketAddr) -> bool {
        self.candidates
            .iter()
            .any(|c| c.parse::<SocketAddr>().is_ok_and(|c| c == addr))
    }

    fn of(remote: &RemoteMedia) -> Self {
        Self::new(&remote.ice, &remote.keys, &remote.candidates)
    }

    fn mode(&self) -> sdp::KeyKind {
        match self.key {
            KeySummary::Sdes(_) => sdp::KeyKind::Sdes,
            KeySummary::Dtls(..) => sdp::KeyKind::Dtls,
        }
    }

    /// Our role in the stream's DTLS association, if it has one.
    fn dtls_role(&self) -> Option<DtlsRole> {
        match self.key {
            KeySummary::Dtls(_, role) => Some(role),
            KeySummary::Sdes(_) => None,
        }
    }

    /// Only UDP candidates count: those are the ones Snak can reach.
    fn new(ice: &IceCredentials, keys: &RemoteKeys, candidates: &[IceCandidate]) -> Self {
        let mut candidates: Vec<String> = candidates
            .iter()
            .filter(|c| c.transport == ice::Transport::Udp)
            .map(|c| match c.address.parse::<std::net::IpAddr>() {
                Ok(ip) => SocketAddr::new(ip, c.port).to_string(),
                Err(_) => format!("{}:{}", c.address, c.port),
            })
            .collect();
        candidates.sort();
        let key = match keys {
            RemoteKeys::Sdes(key) => {
                KeySummary::Sdes([key.master_key.as_slice(), &key.master_salt].concat())
            }
            RemoteKeys::Dtls { fingerprint, role } => {
                KeySummary::Dtls(fingerprint.as_bytes().to_vec(), *role)
            }
        };
        Self {
            ice: (ice.ufrag.clone(), ice.pwd.clone()),
            key,
            candidates,
        }
    }
}

/// What a renegotiation asks of one running stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Move {
    Stay,
    /// Same path, new keys: a new SDES key for what the far end sends, or
    /// a new DTLS handshake for a new fingerprint or role.
    Rekey,
    /// New candidates or ICE credentials: check them, then send there.
    RestartIce {
        rekey: bool,
    },
    /// The far end moved to candidates Snak can't reach: TCP only.
    TcpOnly {
        rekey: bool,
    },
}

/// Compares the far end a stream runs against with what a renegotiation
/// says, so only what moved is redone.
fn plan(running: &RemoteSummary, newer: &RemoteSummary) -> Move {
    let rekey = running.key != newer.key;
    let moved = running.ice != newer.ice || running.candidates != newer.candidates;
    match (moved, newer.candidates.is_empty(), rekey) {
        (true, true, _) => Move::TcpOnly { rekey },
        (true, false, _) => Move::RestartIce { rekey },
        (false, _, true) => Move::Rekey,
        (false, _, false) => Move::Stay,
    }
}

/// What a renegotiation says about one stream's far end.
struct Target<'a> {
    newer: &'a RemoteSummary,
    ice: &'a IceCredentials,
    keys: &'a RemoteKeys,
    candidates: &'a [IceCandidate],
}

/// Our side of one stream, as a renegotiation needs it.
struct LocalSide<'a> {
    ice: &'a IceCredentials,
    controlling: bool,
    key: &'a SrtpKeyingMaterial,
    dtls: &'a Arc<DtlsIdentity>,
}

/// An ICE restart a renegotiation left to do on one stream.
struct RestartJob {
    stream: Stream,
    local_ice: IceCredentials,
    remote_ice: IceCredentials,
    controlling: bool,
    candidates: Vec<IceCandidate>,
    newer: RemoteSummary,
}

/// A renegotiation's ICE restarts, on the session they move.
struct Restarts {
    far: FarEnd,
    jobs: Vec<RestartJob>,
    /// Why the call can't follow this renegotiation and ends.
    end: Option<&'static str>,
}

impl Restarts {
    fn is_empty(&self) -> bool {
        self.jobs.is_empty() && self.end.is_none()
    }
}

/// A renegotiation asked a running stream to switch between SDES and DTLS
/// keys. The media path keys one way for the whole call.
const KEYS_SWITCHED: &str = "keys-switched";
/// A stream's DTLS handshake failed for good.
const DTLS_FAILED: &str = "dtls-failed";

/// Does the part of what [`plan`] asks on `stream` that can't wait: new
/// keys go in at once, as the far end may use them as soon as our answer
/// is in, and `running` takes them. An SDES key replaces the far end's;
/// a new fingerprint or role starts a new DTLS handshake while media goes
/// on under the old keys. Leaves the ICE restart and the handshake to watch
/// in `restarts`. Logs say what moved, never keys or addresses.
fn prepare_stream(
    restarts: &mut Restarts,
    stream: Stream,
    running: &mut RemoteSummary,
    target: Target<'_>,
    local: &LocalSide<'_>,
) {
    let step = plan(running, target.newer);
    let rekey = match step {
        Move::Stay => return,
        Move::Rekey => true,
        Move::RestartIce { rekey } | Move::TcpOnly { rekey } => rekey,
    };
    if rekey {
        let renewed = match target.keys.keying(local.key, local.dtls) {
            Keying::Sdes { remote, .. } => restarts.far.rekey(stream, &remote),
            Keying::Dtls(params) => restarts.far.rehandshake(stream, params),
        };
        match renewed {
            Ok(()) => {
                tracing::info!(?stream, "call: the far end's new keys are in use");
                running.key = target.newer.key.clone();
            }
            Err(_) => tracing::warn!(?stream, "call: the far end's new keys could not be used"),
        }
    }
    match step {
        Move::RestartIce { .. } => restarts.jobs.push(RestartJob {
            stream,
            local_ice: local.ice.clone(),
            remote_ice: target.ice.clone(),
            controlling: local.controlling,
            candidates: target.candidates.to_vec(),
            newer: target.newer.clone(),
        }),
        Move::TcpOnly { .. } => {
            tracing::warn!(
                ?stream,
                "call: the far end now offers only TCP candidates, which Snak can't use; \
                 keeping the current path"
            );
        }
        Move::Stay | Move::Rekey => {}
    }
}

/// How long the mute report may hold up accepting, while the caller hears
/// ringing.
const MUTE_REPORT_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Attaches to a ringing call as `caller`, once: the attachment `slot`
/// holds when it was made as the same participant, else a new one kept
/// there, so a ring that moved us to another participant id gets a leg
/// joined as that id. The old leg leaves its conversation first, briefly
/// waited for, so a leave Teams matched by endpoint rather than
/// participant can't drop the new leg. `None`
/// once the attachment was abandoned; an attach that lands after that lets
/// its leg go.
async fn attach_once(
    calls: &TeamsCalls,
    caller: &Caller,
    session: &PushSession,
    offer: &IncomingOffer,
    slot: &AttachSlot,
) -> Result<Option<AttachedCall>, CoreError> {
    let _turn = slot.attaching.lock().await;
    let old = {
        let mut state = lock(&slot.state);
        if state.abandoned.is_some() {
            return Ok(None);
        }
        if let Some(held) = &state.attached
            && held.participant_id == caller.participant_id
        {
            return Ok(Some(held.call.clone()));
        }
        state.attached.take()
    };
    if let Some(old) = old {
        tracing::debug!("call: attaching again as another participant; leaving the old leg first");
        let leaving = let_go(calls, &old, Release::Leave, &caller.chain_id);
        if tokio::time::timeout(MUTE_REPORT_TIMEOUT, leaving)
            .await
            .is_err()
        {
            tracing::debug!("call: leaving the old leg timed out; attaching anyway");
        }
    }
    let attached = calls.attach(caller, session, offer).await?;
    let callbacks = Callbacks::new(session);
    let held = Held {
        leave: attached
            .leave
            .as_ref()
            .map(|url| Leave::new(url.clone(), caller, &callbacks)),
        call: attached.clone(),
        participant_id: caller.participant_id.clone(),
    };
    let abandoned = {
        let mut state = lock(&slot.state);
        if state.abandoned.is_none() {
            state.attached = Some(held.clone());
        }
        state.abandoned
    };
    if let Some(release) = abandoned {
        let_go(calls, &held, release, &caller.chain_id).await;
        return Ok(None);
    }
    Ok(Some(attached))
}

/// Lets go of a leg attached for a call Snak won't answer, as `release`
/// says.
async fn let_go(calls: &TeamsCalls, held: &Held, release: Release, chain: &str) {
    let sent = match release {
        Release::Reject => match &held.call.reject {
            Some(reject) => calls.reject(reject, chain).await,
            None => {
                tracing::debug!("call: no reject link for the attached leg");
                return;
            }
        },
        Release::Leave => match &held.leave {
            Some(leave) => calls.leave(leave, false).await,
            None => {
                tracing::debug!("call: no leave link for the attached leg");
                return;
            }
        },
    };
    match sent {
        Ok(()) => tracing::debug!(?release, "call: attached leg let go"),
        Err(e) => {
            tracing::debug!(?release, error = %kind(&e), "call: letting the attached leg go failed")
        }
    }
}

/// Tells the joined conversation what our endpoint can do after accepting,
/// as the web client does. Best effort, and as brief as the mute report:
/// the call goes on without it.
async fn report_endpoint_metadata(
    calls: &TeamsCalls,
    session: &PushSession,
    caller: &Caller,
    attached: &AttachedCall,
) {
    let Some(url) = &attached.update_endpoint_metadata else {
        return;
    };
    let report = calls.update_endpoint_metadata(caller, session, url);
    match tokio::time::timeout(MUTE_REPORT_TIMEOUT, report).await {
        Ok(Ok(())) => tracing::debug!("call: endpoint metadata reported"),
        Ok(Err(e)) => tracing::debug!(error = %kind(&e), "call: endpoint metadata not reported"),
        Err(_) => tracing::debug!("call: endpoint metadata report timed out"),
    }
}

/// Our answers to one call's media offers, each waiting for the one
/// queued before it.
#[derive(Default)]
struct AnswerQueue {
    last: Option<oneshot::Receiver<()>>,
}

impl AnswerQueue {
    /// A place behind every answer queued so far.
    fn queue(&mut self) -> AnswerPlace {
        let (done, next) = oneshot::channel();
        AnswerPlace {
            after: self.last.replace(next),
            done,
        }
    }
}

/// One answer's place in an [`AnswerQueue`].
struct AnswerPlace {
    after: Option<oneshot::Receiver<()>>,
    done: oneshot::Sender<()>,
}

/// Holding it is an answer's turn; dropping it lets the next one go.
struct AnswerTurn {
    done: oneshot::Sender<()>,
}

impl AnswerTurn {
    /// Lets the next queued answer go; dropping the turn does the same.
    fn pass_on(self) {
        self.done.send(()).ok();
    }
}

impl AnswerPlace {
    /// Waits until every answer queued before this one went out or gave up.
    async fn turn(self) -> AnswerTurn {
        if let Some(after) = self.after {
            after.await.ok();
        }
        AnswerTurn { done: self.done }
    }
}

/// An offer's generation and its place among the call's answers, given
/// out in the order offers come.
struct OfferTicket {
    generation: u64,
    place: AnswerPlace,
}

/// How long one answer to the far end's media may take; later answers
/// wait behind it.
const ANSWER_POST_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(15)
};

/// `answer`, given up on after [`ANSWER_POST_TIMEOUT`].
async fn post_in_time(answer: impl Future<Output = Result<(), String>>) -> Result<(), String> {
    tokio::time::timeout(ANSWER_POST_TIMEOUT, answer)
        .await
        .unwrap_or_else(|_| Err("answering the far end's media timed out".into()))
}

/// Whether an offer brings video Snak could take: asked for, an H.264
/// format, and an m-line that isn't refused with port 0.
fn offers_live_video(asked: bool, offer: &str) -> bool {
    asked
        && sdp::parse_sdp_offer(offer)
            .ok()
            .and_then(|info| info.video)
            .is_some_and(|video| video.port != 0 && video.h264.is_some())
}

/// Whether to keep sending keep-alives after `result`: only a leg Teams
/// no longer knows (404) stops them, as in the web client.
fn keep_alive_goes_on(result: &Result<(), CoreError>) -> bool {
    !matches!(result, Err(CoreError::Http { status: 404, .. }))
}

impl RemoteMedia {
    /// The far end's audio, keyed in `mode` when a running stream fixes it.
    fn from_sdp(answer: &str, side: FarSdp, mode: Option<sdp::KeyKind>) -> Result<Self, String> {
        let info = sdp::parse_sdp_offer(answer).map_err(|e| format!("bad SDP: {e}"))?;
        let keys = sdp::offered_keys(answer, "audio", mode, side.exchange())
            .and_then(|offered| RemoteKeys::read(&offered, side, mode))
            .ok_or("the far end's audio has neither a usable SDES key nor a DTLS fingerprint")?;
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
            keys,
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
async fn open_video_socket(ip: IpAddr) -> Result<(UdpSocket, Vec<IceCandidate>), ChatError> {
    let socket = UdpSocket::bind((ip, 0))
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
    keys: RemoteKeys,
    candidates: Vec<IceCandidate>,
    format: video::H264Format,
}

impl RemoteVideo {
    /// `None` when the SDP refuses video (port 0) or leaves out something
    /// it needs.
    fn from_sdp(answer: &str, side: FarSdp, mode: Option<sdp::KeyKind>) -> Option<Self> {
        let info = sdp::parse_sdp_offer(answer).ok()?.video?;
        if info.port == 0 {
            return None;
        }
        let format = info.h264?;
        let offered = sdp::offered_keys(answer, "video", mode, side.exchange())?;
        let keys = RemoteKeys::read(&offered, side, mode)?;
        let candidates = ice::parse_candidates_from_sdp_section(answer, "video");
        if candidates.is_empty() {
            return None;
        }
        Some(Self {
            ice: IceCredentials {
                ufrag: info.ice_ufrag,
                pwd: info.ice_pwd,
            },
            keys,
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
    dtls: Arc<DtlsIdentity>,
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
    side: FarSdp,
    controlling: bool,
) -> Option<VideoConfig> {
    let LocalVideoParts {
        socket,
        ice: local_ice,
        key: local_key,
        dtls,
        seen,
        picture,
        ssrc,
        camera,
    } = local;
    let Some(remote) = RemoteVideo::from_sdp(answer, side, None) else {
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
        keying: remote.keys.keying(&local_key, &dtls),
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
mod e2e;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::{Acceptance, CallEnd};

    fn accepted() -> CallSignal {
        CallSignal::Accepted(Box::new(Acceptance {
            sdp_answer: None,
            call_leg: None,
            end: None,
            keep_alive: None,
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
    fn a_stalled_dtls_handshake_gives_up_before_the_call_stops_waiting_for_its_keys() {
        assert!(
            snak_calls::dtls::HANDSHAKE_TIMEOUT < DTLS_TIMEOUT,
            "the handshake's own timeout reports why; the call's wait only says it took too long"
        );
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
    fn remote_media_needs_keys_snak_can_use() {
        let unusable = "v=0\r\nm=audio 5000 RTP/SAVP 0\r\na=ice-ufrag:u\r\na=ice-pwd:p\r\n\
a=fingerprint:sha-256 AA\r\na=candidate:1 1 UDP 2130706431 10.0.0.1 5000 typ host\r\n";
        assert!(
            RemoteMedia::from_sdp(unusable, FarSdp::Answer, None)
                .is_err_and(|e| e.contains("SDES") && e.contains("DTLS"))
        );
    }

    fn dtls_media(setup: &str) -> String {
        let fingerprint = ["AB"; 32].join(":");
        format!(
            "v=0\r\nm=audio 5000 RTP/SAVP 0\r\na=ice-ufrag:u\r\na=ice-pwd:p\r\n\
a=fingerprint:sha-256 {fingerprint}\r\na=setup:{setup}\r\n\
a=candidate:1 1 UDP 2130706431 10.0.0.1 5000 typ host\r\n"
        )
    }

    fn role_in(sdp: &str, side: FarSdp) -> Option<DtlsRole> {
        match RemoteMedia::from_sdp(sdp, side, None).ok()?.keys {
            RemoteKeys::Dtls { role, .. } => Some(role),
            RemoteKeys::Sdes(_) => None,
        }
    }

    #[test]
    fn remote_media_reads_a_dtls_fingerprint_and_the_role_its_setup_leaves_us() {
        let fresh = FarSdp::Offer { current: None };
        assert_eq!(
            role_in(&dtls_media("passive"), fresh),
            Some(DtlsRole::Client)
        );
        assert_eq!(
            role_in(&dtls_media("active"), fresh),
            Some(DtlsRole::Server)
        );
        assert_eq!(
            role_in(&dtls_media("actpass"), fresh),
            Some(DtlsRole::Client)
        );
        let running = FarSdp::Offer {
            current: Some(DtlsRole::Server),
        };
        assert_eq!(
            role_in(&dtls_media("actpass"), running),
            Some(DtlsRole::Server)
        );
        assert_eq!(
            role_in(&dtls_media("active"), FarSdp::Answer),
            Some(DtlsRole::Server)
        );
        assert_eq!(
            role_in(&dtls_media("passive"), FarSdp::Answer),
            Some(DtlsRole::Client)
        );
        assert_eq!(role_in(&dtls_media("actpass"), FarSdp::Answer), None);
    }

    #[test]
    fn remote_media_reads_key_credentials_and_candidates() {
        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 30]);
        let answer = format!(
            "v=0\r\nm=audio 5000 RTP/SAVP 0\r\na=ice-ufrag:remoteu\r\na=ice-pwd:remotepwd\r\n\
a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key}|2^31\r\n\
a=candidate:1 1 UDP 2130706431 10.0.0.1 5000 typ host\r\n"
        );
        let remote = RemoteMedia::from_sdp(&answer, FarSdp::Answer, None).expect("parses");
        assert_eq!(remote.ice.ufrag, "remoteu");
        assert_eq!(remote.candidates.len(), 1);
        assert!(matches!(remote.keys, RemoteKeys::Sdes(ref key) if key.master_key == [7u8; 16]));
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
        let remote =
            RemoteVideo::from_sdp(&av_answer("X-H264UC"), FarSdp::Answer, None).expect("video");
        assert_eq!(remote.ice.ufrag, "vu");
        assert!(matches!(remote.keys, RemoteKeys::Sdes(ref key) if key.master_key == [9u8; 16]));
        assert_eq!(remote.format.payload_type, 122);
        assert!(matches!(remote.wrapping(), Wrapping::MicrosoftSvc(_)));
        assert_eq!(remote.candidates.len(), 1);
    }

    #[test]
    fn a_plain_h264_answer_is_sent_unwrapped() {
        let remote =
            RemoteVideo::from_sdp(&av_answer("H264"), FarSdp::Answer, None).expect("video");
        assert!(matches!(remote.wrapping(), Wrapping::Plain));
    }

    #[test]
    fn an_answer_without_h264_video_stays_audio_only() {
        assert!(RemoteVideo::from_sdp(&av_answer("H263"), FarSdp::Answer, None).is_none());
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
    fn the_microphone_stays_closed_while_muted_ringing_or_answering() {
        assert!(!wants_microphone(Stage::Ringing, false));
        assert!(!wants_microphone(Stage::Answering, false));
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
            camera_ticket: Arc::default(),
            camera_wanted: false,
            camera_in_use: None,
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
        /// The camera name each open asked for.
        names: Arc<Mutex<Vec<Option<String>>>>,
    }

    fn gated_control() -> (Arc<CallControl>, Gate) {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let opens = Arc::new(AtomicU64::new(0));
        let counted = opens.clone();
        let names = Arc::new(Mutex::new(Vec::new()));
        let asked = names.clone();
        let control = CallControl::with_camera(
            Arc::new(move |name, clock, preview| {
                counted.fetch_add(1, Ordering::Relaxed);
                lock(&asked).push(name);
                entered_tx.send(()).ok();
                lock(&release_rx).recv().ok();
                CameraSource::start(|| Ok(Grey), TEST_CAMERA, clock, Some(preview))
                    .map_err(|e| e.to_string())
            }),
            test_resolver(),
        );
        (
            Arc::new(control),
            Gate {
                entered,
                release,
                opens,
                names,
            },
        )
    }

    /// The test system's cameras: the default and a desk camera.
    const DEFAULT_CAMERA: &str = "Default camera";

    fn test_resolver() -> CameraResolver {
        Arc::new(|name| {
            Some(match name {
                Some(name) if name != "Gone" => name.to_string(),
                _ => DEFAULT_CAMERA.to_string(),
            })
        })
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
        let crypto = gathered.answer_crypto().expect("keys");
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
        control.on_call_stopped("c1", CallStopReason::AnsweredElsewhere);
        assert!(lock(&control.active).is_some());
        control.on_call_stopped("c1", CallStopReason::Ended);
        assert!(lock(&control.active).is_none());
        assert!(matches!(rx.recv().await, Some(Event::CallEnded(ref c)) if *c == id));
    }

    #[tokio::test]
    async fn a_stopped_call_drops_its_offer() {
        let control = Arc::new(CallControl::default());
        control.keep_offer(offer("c1"));
        control.on_call_stopped("c1", CallStopReason::Ended);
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

    fn summary(offer: &str) -> RemoteSummary {
        RemoteSummary::of(&RemoteMedia::from_sdp(offer, FarSdp::Answer, None).expect("media"))
    }

    #[test]
    fn a_renegotiation_redoes_only_what_moved_in_the_far_ends_media() {
        let running = summary(&remote_offer("ru", "rp", 1, "10.0.0.1 3480"));
        assert_eq!(plan(&running, &running.clone()), Move::Stay);
        assert_eq!(
            plan(
                &running,
                &summary(&remote_offer("ru", "rp", 2, "10.0.0.1 3480"))
            ),
            Move::Rekey
        );
        assert_eq!(
            plan(
                &running,
                &summary(&remote_offer("rx", "rp", 1, "10.0.0.1 3480"))
            ),
            Move::RestartIce { rekey: false }
        );
        assert_eq!(
            plan(
                &running,
                &summary(&remote_offer("ru", "rp", 1, "10.0.0.2 3480"))
            ),
            Move::RestartIce { rekey: false }
        );
        assert_eq!(
            plan(
                &running,
                &summary(&remote_offer("rx", "ry", 3, "10.0.0.2 50000"))
            ),
            Move::RestartIce { rekey: true }
        );
    }

    #[test]
    fn tcp_only_candidates_keep_the_current_path() {
        let running = summary(&remote_offer("ru", "rp", 1, "10.0.0.1 3480"));
        let tcp = |key| {
            remote_offer("rx", "rp", key, "10.0.0.1 3480").replace(
                " 1 UDP 2130706431 10.0.0.1 3480 typ host",
                " 1 TCP-ACT 2130706431 10.0.0.9 443 typ host",
            )
        };
        assert_eq!(
            plan(&running, &summary(&tcp(1))),
            Move::TcpOnly { rekey: false }
        );
        assert_eq!(
            plan(&running, &summary(&tcp(2))),
            Move::TcpOnly { rekey: true }
        );
    }

    #[test]
    fn an_ice_lite_far_end_is_noticed() {
        let offer = remote_offer("ru", "rp", 1, "10.0.0.1 3480");
        assert!(
            !RemoteMedia::from_sdp(&offer, FarSdp::Answer, None)
                .expect("media")
                .ice_lite
        );
        let lite = offer.replacen("m=audio", "a=ice-lite\r\nm=audio", 1);
        assert!(
            RemoteMedia::from_sdp(&lite, FarSdp::Answer, None)
                .expect("media")
                .ice_lite
        );
    }

    fn test_leave() -> Leave {
        let caller = Caller::new("8:orgid:a".into(), String::new());
        let session = crate::trouter::PushSession::for_tests(
            "endpoint-1",
            "https://pub.trouter.teams.microsoft.com:3443/v4/f/session/",
        );
        let url =
            Url::parse("https://api.flightproxy.teams.microsoft.com/conv/1/leave").expect("url");
        Leave::new(url, &caller, &Callbacks::new(&session))
    }

    fn leaves(goodbyes: &[Goodbye]) -> Vec<String> {
        goodbyes
            .iter()
            .map(|g| match g {
                Goodbye::Leave(_, cancelled) => format!("leave cancelled={cancelled}"),
                Goodbye::End(_) => "end".into(),
                Goodbye::Reject(_) => "reject".into(),
            })
            .collect()
    }

    #[tokio::test]
    async fn a_placed_call_hung_up_while_ringing_is_called_off() {
        let control = CallControl::default();
        let id = CallId("c1".into());
        let mut call = active(&id, Stage::Ringing).await;
        call.direction = Direction::Placed;
        call.leave = Some(test_leave());
        *lock(&control.active) = Some(call);
        let farewell = control.finish(&id).await.expect("ended");
        assert_eq!(leaves(&farewell.goodbyes()), ["leave cancelled=true"]);
    }

    #[tokio::test]
    async fn an_answered_call_leaves_without_a_cancel_and_falls_back_to_its_end() {
        let control = CallControl::default();
        let id = CallId("c1".into());
        let mut call = active(&id, Stage::Ringing).await;
        call.leave = Some(test_leave());
        call.end = Url::parse("https://api.cc.skype.com/leg/1/end").ok();
        *lock(&control.active) = Some(call);
        let farewell = control.finish(&id).await.expect("ended");
        assert_eq!(
            leaves(&farewell.goodbyes()),
            ["leave cancelled=false", "end"]
        );
    }

    #[test]
    fn goodbyes_try_leave_then_end_and_reject_only_without_an_end() {
        let url = |path: &str| Url::parse(&format!("https://api.cc.skype.com/{path}")).ok();
        let farewell = |leave: bool, end: bool, reject: bool| Farewell {
            end: if end { url("end") } else { None },
            reject: if reject { url("reject") } else { None },
            leave: leave.then(test_leave),
            cancelled: false,
            end_first: false,
            chain: "c1".into(),
        };
        assert_eq!(
            leaves(&farewell(true, true, true).goodbyes()),
            ["leave cancelled=false", "end"]
        );
        assert_eq!(leaves(&farewell(false, true, true).goodbyes()), ["end"]);
        assert_eq!(leaves(&farewell(false, false, true).goodbyes()), ["reject"]);
        assert!(farewell(false, false, false).goodbyes().is_empty());
        let inline = Farewell {
            end_first: true,
            ..farewell(true, true, false)
        };
        assert_eq!(leaves(&inline.goodbyes()), ["end", "leave cancelled=false"]);
    }

    #[test]
    fn every_request_about_a_ringing_call_uses_one_participant() {
        let now = Instant::now();
        let mut offers = Offers::default();
        offers.keep(offer("c1"), now);
        let make = || Caller::new("8:orgid:a".into(), String::new());
        let first = offers.caller("c1", now, make);
        let again = offers.caller("c1", now, make);
        assert_eq!(first.participant_id, again.participant_id);
        let unknown = offers.caller("c9", now, make);
        assert_ne!(unknown.participant_id, first.participant_id);
    }

    #[test]
    fn a_ringing_call_speaks_as_the_participant_its_ring_named() {
        let now = Instant::now();
        let mut offers = Offers::default();
        let mut named = offer("c1");
        named.participant_id = Some("given-by-teams".into());
        offers.keep(named, now);
        let make = || Caller::new("8:orgid:a".into(), String::new());
        assert_eq!(
            offers.caller("c1", now, make).participant_id,
            "given-by-teams"
        );
        assert_eq!(
            offers.caller("c1", now, make).participant_id,
            "given-by-teams"
        );
    }

    #[test]
    fn a_ringing_calls_requests_chain_on_its_call_id() {
        let now = Instant::now();
        let mut offers = Offers::default();
        offers.keep(offer("c1"), now);
        let make = || Caller::new("8:orgid:a".into(), String::new());
        let first = offers.caller("c1", now, make);
        assert_eq!(first.chain_id, "c1");
        assert_eq!(
            offers.caller("c1", now, make).media_leg_id,
            first.media_leg_id,
            "one media leg for the whole call"
        );
    }

    #[test]
    fn a_ring_delivered_again_with_another_participant_id_moves_the_caller_to_it() {
        let now = Instant::now();
        let mut offers = Offers::default();
        let make = || Caller::new("8:orgid:a".into(), String::new());
        offers.keep(offer("c1"), now);
        let unnamed = offers.caller("c1", now, make);
        let mut named = offer("c1");
        named.participant_id = Some("given-later".into());
        offers.keep(named, now);
        let moved = offers.caller("c1", now, make);
        assert_eq!(moved.participant_id, "given-later");
        assert_eq!(moved.mri, unnamed.mri);
    }

    #[tokio::test]
    async fn discarding_a_call_stops_its_keep_alive() {
        let control = Arc::new(CallControl::default());
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Connected).await);
        let sent = counting_keep_alive(&control, &id, None);
        control.discard(&id);
        settle().await;
        assert_eq!(sent.load(Ordering::Relaxed), 0);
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
        let control = Arc::new(CallControl::default());
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Ringing).await);
        assert!(control.check_still_ringing(&id).is_ok());
        control.on_call_stopped("c1", CallStopReason::Ended);
        assert!(control.check_still_ringing(&id).is_err());
        assert!(lock(&control.active).is_none());
    }

    #[tokio::test]
    async fn answered_elsewhere_while_answering_leaves_our_answer_running() {
        let control = Arc::new(CallControl::default());
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Ringing).await);
        control.on_call_stopped("c1", CallStopReason::AnsweredElsewhere);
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
                keying: Keying::Sdes {
                    local: test_key(),
                    remote: test_key(),
                },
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
        active.install_media(
            media,
            &Devices::system().microphone,
            &Arc::default(),
            DeviceTrouble {
                events: None,
                call: CallId("c".into()),
            },
        );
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
        gate.release.send(()).expect("release");
        gate.entered
            .recv()
            .expect("second open started once the first finished");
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
        on.await
            .expect("task")
            .expect("a hung-up call is no error to show");
        assert!(lock(&control.active).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn choosing_a_camera_mid_call_reopens_it_on_that_camera() {
        let (control, gate) = gated_control();
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        gate.release.send(()).expect("release");
        control.set_camera(&id, true).await.expect("on");
        gate.release.send(()).expect("release");
        control
            .set_device(DeviceKind::Camera, Some("Desk camera".into()))
            .await
            .expect("chosen");
        assert!(camera_is_on(&control));
        assert_eq!(*lock(&gate.names), [None, Some("Desk camera".to_string())]);
    }

    #[tokio::test]
    async fn choosing_a_camera_while_it_is_off_opens_it_only_when_turned_on() {
        let (control, gate) = gated_control();
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        control
            .set_device(DeviceKind::Camera, Some("Desk camera".into()))
            .await
            .expect("chosen");
        assert_eq!(gate.opens.load(Ordering::Relaxed), 0);
        assert!(!camera_is_on(&control));
        gate.release.send(()).expect("release");
        control.set_camera(&id, true).await.expect("on");
        assert_eq!(*lock(&gate.names), [Some("Desk camera".to_string())]);
    }

    #[tokio::test]
    async fn choosing_another_name_for_the_running_camera_keeps_it() {
        let (control, gate) = gated_control();
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        gate.release.send(()).expect("release");
        control.set_camera(&id, true).await.expect("on");
        for same in [Some(DEFAULT_CAMERA), Some("Gone"), None] {
            control
                .set_device(DeviceKind::Camera, same.map(str::to_string))
                .await
                .expect("kept");
        }
        assert_eq!(gate.opens.load(Ordering::Relaxed), 1);
        assert!(camera_is_on(&control));
    }

    #[tokio::test]
    async fn a_camera_still_busy_after_the_switch_is_tried_again() {
        let attempts = Arc::new(AtomicU64::new(0));
        let counted = attempts.clone();
        let control = Arc::new(CallControl::with_camera(
            Arc::new(move |name, clock, preview| {
                let busy = name.is_some() && counted.fetch_add(1, Ordering::Relaxed) < 2;
                if busy {
                    return Err("busy".into());
                }
                CameraSource::start(|| Ok(Grey), TEST_CAMERA, clock, Some(preview))
                    .map_err(|e| e.to_string())
            }),
            test_resolver(),
        ));
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        control.set_camera(&id, true).await.expect("on");
        control
            .set_device(DeviceKind::Camera, Some("Desk camera".into()))
            .await
            .expect("opens on the third try");
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
        assert!(camera_is_on(&control));
    }

    #[tokio::test]
    async fn a_camera_that_fails_to_reopen_counts_as_off() {
        let control = Arc::new(CallControl::with_camera(
            Arc::new(|name, clock, preview| match name {
                None => CameraSource::start(|| Ok(Grey), TEST_CAMERA, clock, Some(preview))
                    .map_err(|e| e.to_string()),
                Some(_) => Err("busy".into()),
            }),
            test_resolver(),
        ));
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        control.set_camera(&id, true).await.expect("on");
        assert!(
            control
                .set_device(DeviceKind::Camera, Some("Busy camera".into()))
                .await
                .is_err()
        );
        assert!(!camera_is_on(&control));
        assert_eq!(
            control.device(DeviceKind::Camera),
            None,
            "the next camera opened is the one that worked, not the busy one"
        );
        control
            .set_device(DeviceKind::Camera, None)
            .await
            .expect("nothing to reopen");
        assert!(!camera_is_on(&control));
    }

    #[tokio::test]
    async fn turning_the_camera_off_stops_a_retrying_switch() {
        let attempts = Arc::new(AtomicU64::new(0));
        let counted = attempts.clone();
        let control = Arc::new(CallControl::with_camera(
            Arc::new(move |name, clock, preview| match name {
                None => CameraSource::start(|| Ok(Grey), TEST_CAMERA, clock, Some(preview))
                    .map_err(|e| e.to_string()),
                Some(_) => {
                    counted.fetch_add(1, Ordering::Relaxed);
                    Err("busy".into())
                }
            }),
            test_resolver(),
        ));
        let id = CallId("c1".into());
        let video = test_video().await;
        *lock(&control.active) = Some(test_call(&id, Stage::Connected, Some(video), true).await);
        control.set_camera(&id, true).await.expect("on");
        let switching = {
            let control = control.clone();
            tokio::spawn(async move {
                control
                    .set_device(DeviceKind::Camera, Some("Desk camera".into()))
                    .await
            })
        };
        while attempts.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        control.set_camera(&id, false).await.expect("off");
        switching
            .await
            .expect("task")
            .expect("given up quietly, the camera being off");
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert!(!camera_is_on(&control));
    }

    #[test]
    fn device_trouble_reaches_the_app_without_device_names() {
        let (events, mut received) = mpsc::channel(4);
        let trouble = DeviceTrouble {
            events: Some(events),
            call: CallId("c1".into()),
        };
        trouble.report(MICROPHONE_FAILED);
        match received.try_recv() {
            Ok(Event::CallDeviceFailed { call, message }) => {
                assert_eq!(call, CallId("c1".into()));
                assert_eq!(message, MICROPHONE_FAILED);
            }
            other => panic!("expected a device failure, got {other:?}"),
        }
    }

    #[test]
    fn a_speaker_from_an_overtaken_open_is_handed_back() {
        let slot = SpeakerSlot::<&str>::default();
        let echo = EchoReference::default();
        assert!(!slot.started());
        let first = slot.begin();
        let second = slot.begin();
        assert!(slot.started());
        assert_eq!(slot.install(first, "stale", &echo), Some("stale"));
        assert_eq!(slot.install(second, "new", &echo), None);
        assert_eq!(lock(&slot.0).speaker, Some("new"));
    }

    fn speakers(names: &[&'static str]) -> (SpeakerSlot<&'static str>, Arc<Mutex<DeviceChoice>>) {
        let slot = SpeakerSlot::default();
        let generation = slot.begin();
        if let Some(first) = names.first() {
            assert!(
                slot.install(generation, *first, &EchoReference::default())
                    .is_none()
            );
        }
        (slot, Arc::default())
    }

    #[tokio::test]
    async fn a_speaker_that_fails_to_open_leaves_the_old_one_playing() {
        let (slot, devices) = speakers(&["built-in"]);
        lock(&devices).set(DeviceKind::Speaker, Some("Headset".into()));
        let result = open_speaker_with(&slot, &EchoReference::default(), &devices, |_, _| {
            Err("busy".into())
        })
        .await;
        assert_eq!(result, Err("busy".to_string()));
        assert_eq!(lock(&slot.0).speaker, Some("built-in"));
    }

    #[tokio::test]
    async fn a_new_speaker_takes_over_with_the_chosen_name() {
        let (slot, devices) = speakers(&["built-in"]);
        lock(&devices).set(DeviceKind::Speaker, Some("Headset".into()));
        let asked = Arc::new(Mutex::new(None));
        let seen = asked.clone();
        open_speaker_with(
            &slot,
            &EchoReference::default(),
            &devices,
            move |_, name| {
                *lock(&seen) = name;
                Ok("headset")
            },
        )
        .await
        .expect("opens");
        assert_eq!(lock(&asked).as_deref(), Some("Headset"));
        assert_eq!(lock(&slot.0).speaker, Some("headset"));
    }

    #[test]
    fn device_choices_are_kept_per_kind() {
        let mut choice = DeviceChoice::default();
        choice.set(DeviceKind::Speaker, Some("Headphones".into()));
        assert_eq!(
            choice.get(DeviceKind::Speaker).as_deref(),
            Some("Headphones")
        );
        assert_eq!(choice.get(DeviceKind::Microphone), None);
        choice.set(DeviceKind::Speaker, None);
        assert_eq!(choice.get(DeviceKind::Speaker), None);
    }

    #[tokio::test]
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
    fn an_answer_on_its_way_takes_no_acceptance_but_follows_renegotiations() {
        let answering = Some((Stage::Answering, Direction::Answered));
        assert_eq!(step(answering, &accepted()), Step::Ignore);
        assert_eq!(step(answering, &negotiation()), Step::Renegotiate);
        assert_eq!(step(answering, &ended()), Step::End);
    }

    #[tokio::test]
    async fn an_unmute_before_teams_took_our_answer_leaves_the_microphone_closed() {
        let control = CallControl::default();
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Answering).await);
        control.set_muted(&id, false).expect("unmuted");
        let active = lock(&control.active);
        let active = active.as_ref().expect("call");
        assert!(!active.muted);
        assert!(active.microphone.is_closed());
    }

    fn offer_with_progress(call_id: &str) -> IncomingOffer {
        crate::calls::parse_incoming_offer(
            call_id,
            &serde_json::json!({
                "callNotification": {
                    "links": { "progress": "https://api.flightproxy.teams.microsoft.com/cc/v1/forked/1/progress" }
                }
            }),
        )
        .expect("offer")
    }

    #[test]
    fn the_caller_hears_ringing_once_and_only_through_a_progress_link() {
        let now = Instant::now();
        let mut offers = Offers::default();
        offers.keep(offer_with_progress("c1"), now);
        assert!(matches!(
            offers.ringing_once("c1", now),
            Some(Ringing::Progress(l)) if l.path().ends_with("/progress")
        ));
        assert!(offers.ringing_once("c1", now).is_none());
        offers.keep(offer("c2"), now);
        assert!(offers.ringing_once("c2", now).is_none());
        assert!(offers.ringing_once("unknown", now).is_none());
        let attachable = crate::calls::parse_incoming_offer(
            "c3",
            &serde_json::json!({
                "callNotification": { "links": {
                    "attach": "https://api.flightproxy.teams.microsoft.com/cc/v1/forked/3/attach",
                } }
            }),
        )
        .expect("offer");
        offers.keep(attachable, now);
        assert!(matches!(
            offers.ringing_once("c3", now),
            Some(Ringing::Attach { .. })
        ));
        assert!(offers.ringing_once("c3", now).is_none());
        assert!(offers.peek("c1", now).is_some(), "still answerable");
    }

    #[test]
    fn only_a_gone_call_leg_stops_the_keep_alive() {
        let http = |status| {
            Err(CoreError::Http {
                status,
                url: String::new(),
                body: String::new(),
            })
        };
        assert!(keep_alive_goes_on(&Ok(())));
        assert!(keep_alive_goes_on(&http(500)));
        assert!(keep_alive_goes_on(&http(401)));
        assert!(!keep_alive_goes_on(&http(404)));
    }

    const KEEP_ALIVE_TEST_PERIOD: Duration = Duration::from_millis(10);

    fn counting_keep_alive(
        control: &Arc<CallControl>,
        id: &CallId,
        status: Option<u16>,
    ) -> Arc<AtomicU64> {
        let sent = Arc::new(AtomicU64::new(0));
        let counter = sent.clone();
        control.spawn_keep_alive(id, KEEP_ALIVE_TEST_PERIOD, move || {
            counter.fetch_add(1, Ordering::Relaxed);
            async move {
                match status {
                    None => Ok(()),
                    Some(status) => Err(CoreError::Http {
                        status,
                        url: String::new(),
                        body: String::new(),
                    }),
                }
            }
        });
        sent
    }

    async fn settle() {
        tokio::time::sleep(KEEP_ALIVE_TEST_PERIOD * 10).await;
    }

    #[tokio::test]
    async fn keep_alives_repeat_until_the_call_ends() {
        let control = Arc::new(CallControl::default());
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Connected).await);
        let sent = counting_keep_alive(&control, &id, None);
        settle().await;
        assert!(sent.load(Ordering::Relaxed) >= 2, "repeats");
        control.finish(&id).await;
        let at_end = sent.load(Ordering::Relaxed);
        settle().await;
        assert_eq!(
            sent.load(Ordering::Relaxed),
            at_end,
            "stopped by the hang-up"
        );
    }

    #[tokio::test]
    async fn a_404_stops_the_keep_alive_and_a_server_error_does_not() {
        let control = Arc::new(CallControl::default());
        let id = CallId("c1".into());
        *lock(&control.active) = Some(active(&id, Stage::Connected).await);
        let gone = counting_keep_alive(&control, &id, Some(404));
        settle().await;
        assert_eq!(gone.load(Ordering::Relaxed), 1);
        let failing = counting_keep_alive(&control, &id, Some(503));
        settle().await;
        assert!(failing.load(Ordering::Relaxed) >= 2);
    }

    #[tokio::test]
    async fn a_keep_alive_for_a_call_that_is_gone_never_sends() {
        let control = Arc::new(CallControl::default());
        let sent = counting_keep_alive(&control, &CallId("gone".into()), None);
        settle().await;
        assert_eq!(sent.load(Ordering::Relaxed), 0);
    }

    fn av_offer(video_port: u16) -> String {
        av_answer("H264").replace("m=video 5002", &format!("m=video {video_port}"))
    }

    #[test]
    fn a_refused_video_m_line_gets_no_video_ice() {
        assert!(offers_live_video(true, &av_offer(5002)));
        assert!(!offers_live_video(true, &av_offer(0)));
        assert!(!offers_live_video(false, &av_offer(5002)));
        assert!(!offers_live_video(true, &av_answer("H263")));
        assert!(RemoteVideo::from_sdp(&av_offer(5002), FarSdp::Answer, None).is_some());
        assert!(RemoteVideo::from_sdp(&av_offer(0), FarSdp::Answer, None).is_none());
    }

    fn key_of(byte: u8) -> SrtpKeyingMaterial {
        let line = format!(
            "a=crypto:7 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [byte; 30])
        );
        srtp::parse_crypto_line(&line).expect("key")
    }

    /// A far end on `socket` that plays a tone to us.
    fn tone_from(
        socket: Arc<UdpSocket>,
        us: SocketAddr,
        ice: IceCredentials,
        ours: &Active,
        key: u8,
    ) -> MediaSession {
        let agent = IceAgent::new(ice, ours.local_ice.clone(), false).expect("agent");
        MediaSession::start(
            SessionConfig {
                socket,
                remote_addr: us,
                keying: Keying::Sdes {
                    local: key_of(key),
                    remote: ours.local_key.clone(),
                },
                ice: Some(agent),
                video: None,
                ssrc: None,
            },
            Box::new(ToneSource::new(SOUND_TEST_TONE_HZ)),
            Box::new(snak_calls::media::NullSink),
        )
        .expect("far end starts")
    }

    fn heard(control: &CallControl) -> u64 {
        lock(&control.active)
            .as_ref()
            .map_or(0, |a| a.heard.load(Ordering::Relaxed))
    }

    async fn hears_more_than(control: &CallControl, before: u64) {
        let started = Instant::now();
        while heard(control) <= before + 5 {
            assert!(started.elapsed() < Duration::from_secs(5), "nothing heard");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A connected call whose media runs against a far end on loopback.
    async fn running_call(id: &CallId) -> (Arc<CallControl>, MediaSession, Arc<UdpSocket>) {
        let control = Arc::new(CallControl::default());
        let mut call = active(id, Stage::Connected).await;
        let theirs = test_socket().await;
        let their_addr = theirs.local_addr().expect("theirs");
        let our_addr = call.socket.local_addr().expect("ours");
        let ice = IceCredentials {
            ufrag: "ru".into(),
            pwd: "rp".into(),
        };
        let far = tone_from(theirs.clone(), our_addr, ice, &call, 1);
        let media = MediaSession::start(
            SessionConfig {
                socket: call.socket.clone(),
                remote_addr: their_addr,
                keying: Keying::Sdes {
                    local: call.local_key.clone(),
                    remote: key_of(1),
                },
                ice: Some(
                    IceAgent::new(
                        call.local_ice.clone(),
                        IceCredentials {
                            ufrag: "ru".into(),
                            pwd: "rp".into(),
                        },
                        true,
                    )
                    .expect("agent"),
                ),
                video: None,
                ssrc: None,
            },
            Box::new(SilenceSource),
            Box::new(CallSink {
                level: LevelSink {
                    heard: call.heard.clone(),
                },
                speaker: SpeakerSlot::default(),
            }),
        )
        .expect("ours starts");
        call.remote = Some(summary(&remote_offer(
            "ru",
            "rp",
            1,
            &format!("127.0.0.1 {}", their_addr.port()),
        )));
        call.controlling = true;
        call.media = Some(media);
        *lock(&control.active) = Some(call);
        hears_more_than(&control, 0).await;
        (control, far, theirs)
    }

    async fn renegotiate(control: &Arc<CallControl>, id: &CallId, offer: &str) {
        let ended = control
            .negotiate(None, id, Step::Renegotiate, offer, || async { Ok(()) })
            .await;
        assert!(ended.is_none());
    }

    fn restart_handle(control: &CallControl) -> Option<tokio::task::AbortHandle> {
        lock(&control.active)
            .as_ref()
            .and_then(|a| a.restart.clone())
    }

    /// Waits until no ICE restart runs, or the call is gone.
    async fn restarts_done(control: &CallControl) {
        let started = Instant::now();
        while restart_handle(control).is_some_and(|h| !h.is_finished()) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "restart never ended"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn remote_of(control: &CallControl) -> Option<RemoteSummary> {
        lock(&control.active)
            .as_ref()
            .and_then(|a| a.remote.clone())
    }

    fn their_ice() -> IceCredentials {
        IceCredentials {
            ufrag: "ru".into(),
            pwd: "rp".into(),
        }
    }

    #[tokio::test]
    async fn a_renegotiated_key_keeps_the_far_end_heard() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let their_port = theirs.local_addr().expect("theirs").port();
        far.stop().await;
        let offer = remote_offer("ru", "rp", 2, &format!("127.0.0.1 {their_port}"));
        renegotiate(&control, &id, &offer).await;
        assert!(
            restart_handle(&control).is_none(),
            "a key alone needs no ICE"
        );
        let rekeyed = {
            let active = lock(&control.active);
            let active = active.as_ref().expect("call");
            assert!(active.remote == Some(summary(&offer)), "far end followed");
            let us = active.socket.local_addr().expect("ours");
            tone_from(theirs, us, their_ice(), active, 2)
        };
        hears_more_than(&control, heard(&control)).await;
        rekeyed.stop().await;
        control.finish(&id).await;
    }

    #[tokio::test]
    async fn a_far_end_that_moves_is_followed_by_an_ice_restart() {
        let id = CallId("c1".into());
        let (control, far, _) = running_call(&id).await;
        far.stop().await;
        let moved = test_socket().await;
        let moved_addr = moved.local_addr().expect("moved");
        let (us, local_ice) = {
            let active = lock(&control.active);
            let active = active.as_ref().expect("call");
            (
                active.socket.local_addr().expect("ours"),
                active.local_ice.clone(),
            )
        };
        let moved_ice = IceCredentials {
            ufrag: "mu".into(),
            pwd: "mp".into(),
        };
        let offer = remote_offer("mu", "mp", 3, &format!("127.0.0.1 {}", moved_addr.port()));
        let their_agent = IceAgent::new(moved_ice.clone(), local_ice, false).expect("agent");
        let responder = {
            let moved = moved.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1500];
                loop {
                    let Ok((len, from)) = moved.recv_from(&mut buf).await else {
                        continue;
                    };
                    their_agent
                        .handle_stun_request(&moved, &buf[..len], from)
                        .await;
                }
            })
        };
        renegotiate(&control, &id, &offer).await;
        restarts_done(&control).await;
        responder.abort();
        let _ = responder.await;
        let restarted = {
            let active = lock(&control.active);
            let active = active.as_ref().expect("call");
            assert!(active.remote == Some(summary(&offer)), "far end followed");
            tone_from(moved, us, moved_ice, active, 3)
        };
        hears_more_than(&control, heard(&control)).await;
        restarted.stop().await;
        control.finish(&id).await;
    }

    /// An offer that moves the far end to a socket nobody answers on, and
    /// optionally still lists where it was.
    async fn offer_to_nowhere(theirs: &UdpSocket, still_listed: bool) -> (String, Arc<UdpSocket>) {
        let silent = test_socket().await;
        let port = silent.local_addr().expect("silent").port();
        let their_port = theirs.local_addr().expect("theirs").port();
        let offer = remote_offer("zu", "zp", 4, &format!("127.0.0.1 {port}"));
        let offer = if still_listed {
            offer.replace(
                "m=x-data",
                &format!(
                    "a=candidate:2 1 UDP 2130706430 127.0.0.1 {their_port} typ host\r\nm=x-data"
                ),
            )
        } else {
            offer
        };
        (offer, silent)
    }

    #[tokio::test]
    async fn a_failed_ice_restart_on_a_listed_path_keeps_it_and_takes_the_new_key() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let running = remote_of(&control).expect("running");
        let (offer, _silent) = offer_to_nowhere(&theirs, true).await;
        renegotiate(&control, &id, &offer).await;
        assert_eq!(
            remote_of(&control).expect("now").key,
            summary(&offer).key,
            "key in at once"
        );
        restarts_done(&control).await;
        let now = remote_of(&control).expect("call kept");
        assert_eq!(now.ice, running.ice, "path kept");
        assert_eq!(now.candidates, running.candidates, "path kept");
        far.stop().await;
        control.finish(&id).await;
    }

    #[tokio::test]
    async fn a_far_end_that_left_for_an_unreachable_path_ends_the_call() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let (tx, mut rx) = mpsc::channel(4);
        control.set_events(tx);
        let (offer, _silent) = offer_to_nowhere(&theirs, false).await;
        renegotiate(&control, &id, &offer).await;
        let ended = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
        assert!(matches!(ended, Ok(Some(Event::CallEnded(ref c))) if *c == id));
        assert!(lock(&control.active).is_none());
        far.stop().await;
    }

    #[tokio::test]
    async fn a_newer_offer_abandons_an_older_offers_ice_restart() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let (unreachable, _silent) = offer_to_nowhere(&theirs, false).await;
        renegotiate(&control, &id, &unreachable).await;
        let older = restart_handle(&control).expect("restart running");
        let back = remote_offer(
            "ru",
            "rp",
            1,
            &format!("127.0.0.1 {}", theirs.local_addr().expect("theirs").port()),
        );
        renegotiate(&control, &id, &back).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(older.is_finished(), "aborted");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            remote_of(&control) == Some(summary(&back)),
            "call kept on the newest offer"
        );
        hears_more_than(&control, heard(&control)).await;
        far.stop().await;
        control.finish(&id).await;
    }

    #[tokio::test]
    async fn hanging_up_stops_a_running_ice_restart() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let (offer, _silent) = offer_to_nowhere(&theirs, true).await;
        renegotiate(&control, &id, &offer).await;
        let restart = restart_handle(&control).expect("restart running");
        control.finish(&id).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(restart.is_finished());
        far.stop().await;
    }

    #[tokio::test]
    async fn an_offer_that_came_while_connecting_is_applied_once_media_runs() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let media = lock(&control.active)
            .as_mut()
            .and_then(|a| a.media.take())
            .expect("media");
        let at = format!("127.0.0.1 {}", theirs.local_addr().expect("theirs").port());
        let offer = remote_offer("ru", "rp", 5, &at);
        renegotiate(&control, &id, &offer).await;
        assert!(
            remote_of(&control) != Some(summary(&offer)),
            "waits for media"
        );
        if let Some(active) = lock(&control.active).as_mut() {
            assert!(active.pending_offer.is_some());
            active.media = Some(media);
        }
        control.apply_pending(None, &id);
        assert!(remote_of(&control) == Some(summary(&offer)), "applied");
        far.stop().await;
        let rekeyed = {
            let active = lock(&control.active);
            let active = active.as_ref().expect("call");
            let us = active.socket.local_addr().expect("ours");
            tone_from(theirs, us, their_ice(), active, 5)
        };
        hears_more_than(&control, heard(&control)).await;
        rekeyed.stop().await;
        control.finish(&id).await;
    }

    #[tokio::test]
    async fn a_queued_offer_older_than_one_already_applied_is_dropped() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let media = lock(&control.active)
            .as_mut()
            .and_then(|a| a.media.take())
            .expect("media");
        let at = format!("127.0.0.1 {}", theirs.local_addr().expect("theirs").port());
        let (older, newer) = (
            remote_offer("ru", "rp", 6, &at),
            remote_offer("ru", "rp", 7, &at),
        );
        renegotiate(&control, &id, &older).await;
        if let Some(active) = lock(&control.active).as_mut() {
            active.media = Some(media);
        }
        renegotiate(&control, &id, &newer).await;
        assert!(remote_of(&control) == Some(summary(&newer)));
        control.apply_pending(None, &id);
        assert!(
            remote_of(&control) == Some(summary(&newer)),
            "the older queued offer lost"
        );
        far.stop().await;
        control.finish(&id).await;
    }

    /// A socket whose far end answers our first check only once released.
    struct HeldResponder {
        addr: SocketAddr,
        checked: tokio::sync::oneshot::Receiver<()>,
        release: tokio::sync::oneshot::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    }

    async fn held_responder(ice: IceCredentials, ours: IceCredentials) -> HeldResponder {
        let socket = test_socket().await;
        let addr = socket.local_addr().expect("held");
        let (checked_tx, checked) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel::<()>();
        let agent = IceAgent::new(ice, ours, false).expect("agent");
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            let Ok((len, from)) = socket.recv_from(&mut buf).await else {
                return;
            };
            checked_tx.send(()).ok();
            release_rx.await.ok();
            agent.handle_stun_request(&socket, &buf[..len], from).await;
        });
        HeldResponder {
            addr,
            checked,
            release,
            task,
        }
    }

    fn sends_to(control: &CallControl) -> Option<SocketAddr> {
        lock(&control.active)
            .as_ref()
            .and_then(|a| a.media.as_ref())
            .and_then(|m| m.far_end().remote_addr(Stream::Audio).ok())
    }

    #[tokio::test]
    async fn a_newer_offer_stops_an_older_restart_before_its_answer_is_posted() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let path = sends_to(&control).expect("path");
        let local_ice = lock(&control.active)
            .as_ref()
            .map(|a| a.local_ice.clone())
            .expect("ice");
        let moved_ice = IceCredentials {
            ufrag: "hu".into(),
            pwd: "hp".into(),
        };
        let held = held_responder(moved_ice, local_ice).await;
        let away = remote_offer("hu", "hp", 8, &format!("127.0.0.1 {}", held.addr.port()));
        renegotiate(&control, &id, &away).await;
        held.checked.await.expect("the older restart checked");
        let back = remote_offer(
            "ru",
            "rp",
            1,
            &format!("127.0.0.1 {}", theirs.local_addr().expect("theirs").port()),
        );
        let release = held.release;
        let ended = control
            .negotiate(None, &id, Step::Renegotiate, &back, || async move {
                release.send(()).ok();
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(())
            })
            .await;
        assert!(ended.is_none());
        restarts_done(&control).await;
        assert_eq!(
            sends_to(&control),
            Some(path),
            "the older restart never moved the path"
        );
        assert!(remote_of(&control) == Some(summary(&back)));
        held.task.abort();
        far.stop().await;
        control.finish(&id).await;
    }

    #[tokio::test]
    async fn a_failed_answer_still_follows_the_far_end() {
        let id = CallId("c1".into());
        let (control, far, _) = running_call(&id).await;
        let moved = test_socket().await;
        let moved_addr = moved.local_addr().expect("moved");
        let local_ice = lock(&control.active)
            .as_ref()
            .map(|a| a.local_ice.clone())
            .expect("ice");
        let agent = IceAgent::new(
            IceCredentials {
                ufrag: "fu".into(),
                pwd: "fp".into(),
            },
            local_ice,
            false,
        )
        .expect("agent");
        let responder = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            loop {
                let Ok((len, from)) = moved.recv_from(&mut buf).await else {
                    continue;
                };
                agent.handle_stun_request(&moved, &buf[..len], from).await;
            }
        });
        let offer = remote_offer("fu", "fp", 9, &format!("127.0.0.1 {}", moved_addr.port()));
        let ended = control
            .negotiate(None, &id, Step::Renegotiate, &offer, || async {
                Err("Teams refused the answer".to_string())
            })
            .await;
        assert!(ended.is_none());
        restarts_done(&control).await;
        assert!(
            remote_of(&control) == Some(summary(&offer)),
            "key and path followed"
        );
        assert_eq!(sends_to(&control), Some(moved_addr));
        responder.abort();
        far.stop().await;
        control.finish(&id).await;
    }

    #[tokio::test]
    async fn a_hung_answer_does_not_hold_up_the_next_one() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let at = format!("127.0.0.1 {}", theirs.local_addr().expect("theirs").port());
        let hung = {
            let (control, id, offer) = (
                control.clone(),
                id.clone(),
                remote_offer("ru", "rp", 2, &at),
            );
            tokio::spawn(async move {
                control
                    .negotiate(None, &id, Step::Renegotiate, &offer, std::future::pending)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let next = remote_offer("ru", "rp", 3, &at);
        let started = Instant::now();
        renegotiate(&control, &id, &next).await;
        assert!(started.elapsed() < ANSWER_POST_TIMEOUT * 3);
        assert!(hung.await.expect("task").is_none());
        assert!(remote_of(&control) == Some(summary(&next)));
        far.stop().await;
        control.finish(&id).await;
    }

    #[tokio::test]
    async fn overlapping_renegotiations_apply_in_turn_and_the_last_key_wins() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let at = format!("127.0.0.1 {}", theirs.local_addr().expect("theirs").port());
        let (slow_offer, quick_offer) = (
            remote_offer("ru", "rp", 2, &at),
            remote_offer("ru", "rp", 3, &at),
        );
        let order = Arc::new(Mutex::new(Vec::new()));
        let slow = {
            let (control, order) = (control.clone(), order.clone());
            let (id, offer) = (id.clone(), slow_offer.clone());
            tokio::spawn(async move {
                control
                    .negotiate(None, &id, Step::Renegotiate, &offer, || async move {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        lock(&order).push("slow");
                        Ok(())
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let quick_order = order.clone();
        let quick = control
            .negotiate(None, &id, Step::Renegotiate, &quick_offer, || async move {
                lock(&quick_order).push("quick");
                Ok(())
            })
            .await;
        assert!(quick.is_none());
        assert!(slow.await.expect("task").is_none());
        assert_eq!(*lock(&order), ["slow", "quick"], "answers go out in order");
        let key = remote_of(&control).map(|r| r.key);
        assert_eq!(key, Some(summary(&quick_offer).key));
        far.stop().await;
        control.finish(&id).await;
    }

    fn polled_once<F: Future>(future: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
        future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    }

    #[test]
    fn a_later_answer_waits_while_the_earlier_one_holds_its_turn() {
        let mut queue = AnswerQueue::default();
        let (first, second) = (queue.queue(), queue.queue());
        let mut first = std::pin::pin!(first.turn());
        let std::task::Poll::Ready(held) = polled_once(first.as_mut()) else {
            panic!("the first place has its turn at once");
        };
        let mut second = std::pin::pin!(second.turn());
        assert!(polled_once(second.as_mut()).is_pending());
        drop(held);
        assert!(polled_once(second.as_mut()).is_ready());
    }

    #[test]
    fn a_place_dropped_without_its_turn_lets_the_next_answer_go() {
        let mut queue = AnswerQueue::default();
        let (first, second, third) = (queue.queue(), queue.queue(), queue.queue());
        let mut second = std::pin::pin!(second.turn());
        assert!(polled_once(second.as_mut()).is_pending());
        drop(first);
        assert!(polled_once(second.as_mut()).is_ready());
        let mut third = std::pin::pin!(third.turn());
        assert!(polled_once(third.as_mut()).is_ready());
    }

    #[tokio::test]
    async fn offers_apply_in_the_order_they_came_whatever_order_their_work_runs() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let at = format!("127.0.0.1 {}", theirs.local_addr().expect("theirs").port());
        let (first, second) = (
            remote_offer("ru", "rp", 2, &at),
            remote_offer("ru", "rp", 3, &at),
        );
        let first_ticket = control.queue_offer(&id).expect("call runs");
        let second_ticket = control.queue_offer(&id).expect("call runs");
        let order = Arc::new(Mutex::new(Vec::new()));
        let (started, second_started) = oneshot::channel();
        let second_runs_first = {
            let (control, order) = (control.clone(), order.clone());
            let (id, offer) = (id.clone(), second.clone());
            tokio::spawn(async move {
                started.send(()).ok();
                control
                    .negotiate_queued(
                        None,
                        &id,
                        Step::Renegotiate,
                        &offer,
                        second_ticket,
                        || async move {
                            lock(&order).push("second");
                            Ok(())
                        },
                    )
                    .await
            })
        };
        second_started.await.expect("the second offer's work runs");
        let first_order = order.clone();
        let ended = control
            .negotiate_queued(
                None,
                &id,
                Step::Renegotiate,
                &first,
                first_ticket,
                || async move {
                    lock(&first_order).push("first");
                    Ok(())
                },
            )
            .await;
        assert!(ended.is_none());
        assert!(second_runs_first.await.expect("task").is_none());
        assert_eq!(
            *lock(&order),
            ["first", "second"],
            "answers go out in arrival order"
        );
        let key = remote_of(&control).map(|r| r.key);
        assert_eq!(key, Some(summary(&second).key), "the later offer wins");
        far.stop().await;
        control.finish(&id).await;
    }

    #[tokio::test]
    async fn an_end_from_teams_takes_effect_while_an_answer_hangs() {
        let id = CallId("c1".into());
        let (control, far, theirs) = running_call(&id).await;
        let at = format!("127.0.0.1 {}", theirs.local_addr().expect("theirs").port());
        let hung = {
            let (control, id, offer) = (
                control.clone(),
                id.clone(),
                remote_offer("ru", "rp", 2, &at),
            );
            let ticket = control.queue_offer(&id).expect("call runs");
            tokio::spawn(async move {
                control
                    .negotiate_queued(
                        None,
                        &id,
                        Step::Renegotiate,
                        &offer,
                        ticket,
                        std::future::pending,
                    )
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let client = Arc::new(TeamsClient::signed_in_for_tests(
            "00000000-0000-0000-0000-00000000000a",
            "Test User",
        ));
        control.on_signal(&client, None, ended());
        assert!(
            lock(&control.active).is_none(),
            "the end applies before the next push is read"
        );
        assert!(hung.await.expect("task").is_none());
        far.stop().await;
    }

    #[tokio::test]
    async fn ringing_is_reported_only_for_calls_snak_can_answer() {
        let control = CallControl::default();
        let make = || Caller::new("8:orgid:a".into(), String::new());
        control.keep_offer(offer_with_progress("c1"));
        assert!(control.ringing_report("c1", make).is_some());
        assert!(control.ringing_report("c1", make).is_none(), "once");

        let group = crate::calls::parse_incoming_offer(
            "c2",
            &serde_json::json!({
                "callNotification": { "links": { "progress": "https://api.flightproxy.teams.microsoft.com/p" } },
                "conversationInvitation": { "isMultiParty": true }
            }),
        )
        .expect("offer");
        control.keep_offer(group);
        assert!(control.ringing_report("c2", make).is_none(), "group");

        control.keep_offer(offer_with_progress("c3"));
        *lock(&control.active) = Some(active(&CallId("other".into()), Stage::Connected).await);
        assert!(control.ringing_report("c3", make).is_none(), "busy");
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
