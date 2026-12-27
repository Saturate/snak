// Ported from ost (https://github.com/eisbaw/ost, src/calling/media.rs and
// src/calling/test_tone.rs at 0892144), MIT licensed; ost's notice is in
// LICENSE-ost next to this crate's Cargo.toml.

//! A running audio stream: 20 ms PCMU frames from an [`AudioSource`],
//! protected with SRTP and sent over the ICE-selected UDP socket, and
//! inbound SRTP decoded to PCM for an [`AudioSink`]. The same socket keeps
//! answering the peer's ICE checks (RFC 7983 demultiplexing) and carries
//! SRTCP sender reports.
//!
//! An optional H.264 video stream runs next to the audio, on the same socket
//! (told apart by payload type) or on its own, with its own SSRC and SRTP
//! context. Loss on the inbound video sends a PLI; a PLI or FIR from the
//! peer asks the [`VideoSource`] for a keyframe.
//!
//! A renegotiation can move the far end while the session runs: [`FarEnd`]
//! restarts ICE against new candidates and switches to a new peer key
//! without stopping the sources, sinks or SSRCs.
//!
//! Keys come from the SDP ([`Keying::Sdes`]) or from a DTLS handshake on
//! each stream's path ([`Keying::Dtls`]). DTLS records share the socket
//! too, told apart by their first byte; nothing is sent on a stream until
//! its keys are agreed.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{self, MissedTickBehavior};

use crate::dtls::{Association, DtlsParams, ExportedKeys, Failure};
use crate::ice::{self, IceAgent, IceCandidate};
use crate::rtcp::{self, RtpRecvStats, RtpSendStats};
use crate::rtp;
use crate::srtp::{self, SrtpContext, SrtpKeyingMaterial};
use crate::video::{self, Depacketizer, Packetizer, Wrapping};
pub use snak_media::{
    AudioSink, AudioSource, ChannelSink, NullSink, SAMPLE_RATE_HZ, SilenceSource, SwitchedSource,
    ToneSource, VideoFrame, VideoSink, VideoSource, VideoSwitch,
};

const FRAME_INTERVAL: Duration = Duration::from_millis(rtp::PACKET_INTERVAL_MS);
const RTCP_INTERVAL: Duration = Duration::from_secs(5);
const RECV_BUFFER_LEN: usize = 2048;
const RTCP_CNAME: &str = "snak";
const VIDEO_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MIN_PLI_INTERVAL: Duration = Duration::from_millis(250);
const RTP_PAYLOAD_TYPE_MASK: u8 = 0x7F;
/// STUN replies an ICE restart can have waiting; more are dropped, as a
/// lost reply is retried anyway.
const TAP_CAPACITY: usize = 64;
/// DTLS records waiting for the handshake; more are dropped, as DTLS
/// retransmits.
const DTLS_INBOX_CAPACITY: usize = 64;
/// How long the DTLS driver sleeps when its handshake asks for no timer.
const DTLS_IDLE: Duration = Duration::from_secs(3600);
/// How long a DTLS client that starts over (after a failure, or for a
/// renegotiation) waits, dropping what arrives, before its first flight:
/// replies to the flight it gave up on would otherwise reach the new
/// association, and a client takes only one cookie (HelloVerifyRequest),
/// bound to the ClientHello it answered.
const DTLS_RESTART_QUIET: Duration = Duration::from_millis(500);

/// How a stream's SRTP keys are agreed.
#[derive(Clone)]
pub enum Keying {
    /// Both keys came in the SDP, in `a=crypto` lines.
    Sdes {
        /// Ours, the one in our SDP.
        local: SrtpKeyingMaterial,
        /// The peer's, from its SDP.
        remote: SrtpKeyingMaterial,
    },
    /// A DTLS handshake on the stream's path agrees them.
    Dtls(DtlsParams),
}

impl std::fmt::Debug for Keying {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sdes { .. } => f.write_str("Sdes"),
            Self::Dtls(params) => f.debug_tuple("Dtls").field(&params.role).finish(),
        }
    }
}

/// Where a stream's keys are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Security {
    /// A DTLS handshake is running; with an earlier one done, media goes on
    /// under its keys meanwhile.
    Handshaking,
    /// Keys are in use.
    Secured,
    /// The handshake failed, for the reason given, and the stream has no
    /// keys anymore, so nothing goes out or comes in on it.
    Failed(String),
}

/// A socket of its own for video, when its m-line has its own ICE and port.
pub struct VideoTransport {
    pub socket: Arc<UdpSocket>,
    pub remote_addr: SocketAddr,
    /// Answers the peer's ICE checks on this socket. `None` ignores them.
    pub ice: Option<IceAgent>,
}

impl std::fmt::Debug for VideoTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoTransport").finish_non_exhaustive()
    }
}

/// The video half of a session.
pub struct VideoConfig {
    /// From the peer's SDP; must differ from the audio payload type.
    pub payload_type: u8,
    pub wrapping: Wrapping,
    /// Largest RTP payload; [`video::DEFAULT_MTU`] suits most paths.
    pub mtu: usize,
    /// From the video m-line. On the audio socket it must key the way audio
    /// does, and a DTLS video takes the keys of audio's handshake.
    pub keying: Keying,
    pub source: Box<dyn VideoSource>,
    pub sink: Box<dyn VideoSink>,
    /// `None` shares the audio socket. Teams gives video its own ICE
    /// credentials and port (no BUNDLE), which needs `Some`.
    pub transport: Option<VideoTransport>,
    /// The video SSRC our SDP advertised; `None` picks one at random.
    pub ssrc: Option<u32>,
}

impl std::fmt::Debug for VideoConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoConfig")
            .field("payload_type", &self.payload_type)
            .field("mtu", &self.mtu)
            .finish_non_exhaustive()
    }
}

/// Counters for one session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MediaStats {
    pub packets_sent: u64,
    pub packets_received: u64,
    pub rtcp_sent: u64,
    pub rtcp_received: u64,
    pub stun_answered: u64,
    /// Inbound SRTP or SRTCP that failed authentication, was replayed or
    /// fell outside the replay window.
    pub rejected: u64,
    /// Datagrams from an address other than the selected peer, or that are
    /// none of STUN, RTP or RTCP.
    pub ignored: u64,
    pub video_packets_sent: u64,
    pub video_packets_received: u64,
    /// Access units handed to the [`VideoSink`].
    pub video_frames_received: u64,
    /// Access units thrown away as incomplete, malformed, oversized, or
    /// waiting for a keyframe.
    pub video_frames_dropped: u64,
    /// Picture loss indications sent to the peer.
    pub pli_sent: u64,
    /// PLI and FIR from the peer handed to the [`VideoSource`].
    pub keyframe_requests: u64,
    /// DTLS associations started over after a protocol failure before
    /// keys, as a forged record can cause.
    pub dtls_retries: u64,
}

/// What a session needs once ICE has picked a path.
pub struct SessionConfig {
    /// The socket ICE ran on; the session keeps using it.
    pub socket: Arc<UdpSocket>,
    pub remote_addr: SocketAddr,
    pub keying: Keying,
    /// Answers the peer's ICE checks during the call. `None` ignores them.
    pub ice: Option<IceAgent>,
    /// `None` makes an audio-only session.
    pub video: Option<VideoConfig>,
    /// The audio SSRC our SDP advertised; `None` picks one at random.
    pub ssrc: Option<u32>,
}

impl std::fmt::Debug for SessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionConfig")
            .field("remote_addr", &self.remote_addr)
            .field("video", &self.video)
            .finish_non_exhaustive()
    }
}

/// Where one stream's SRTP keys are.
enum KeyState {
    /// Not agreed yet, or the handshake that would have given them failed;
    /// a newer handshake can still key the stream.
    Waiting,
    Keyed(Box<SrtpContext>),
    /// The stream was given up: only a handshake asked for this stream on
    /// its own path keys it again, never one on a path it shares with audio.
    GivenUp,
}

/// One stream's SRTP context, empty until its keys are agreed.
struct StreamKeys(Mutex<KeyState>);

impl StreamKeys {
    fn new(keying: &Keying) -> Self {
        Self(Mutex::new(match keying {
            Keying::Sdes { local, remote } => {
                KeyState::Keyed(Box::new(srtp::create_context(local, remote)))
            }
            Keying::Dtls(_) => KeyState::Waiting,
        }))
    }

    fn with<T>(&self, f: impl FnOnce(&mut SrtpContext) -> Result<T>) -> Result<T> {
        match &mut *lock(&self.0) {
            KeyState::Keyed(ctx) => f(ctx),
            KeyState::Waiting => bail!("no SRTP keys yet"),
            KeyState::GivenUp => bail!("the stream was given up"),
        }
    }

    fn protect(&self, packet: &[u8]) -> Result<Vec<u8>> {
        self.with(|ctx| srtp::protect(ctx, packet))
    }

    fn protect_rtcp(&self, packet: &[u8]) -> Result<Vec<u8>> {
        self.with(|ctx| srtp::protect_rtcp(ctx, packet))
    }

    fn unprotect(&self, packet: &[u8]) -> Result<Vec<u8>> {
        self.with(|ctx| srtp::unprotect(ctx, packet))
    }

    fn unprotect_rtcp(&self, packet: &[u8]) -> Result<Vec<u8>> {
        self.with(|ctx| srtp::unprotect_rtcp(ctx, packet))
    }

    fn rekey_remote(&self, remote: &SrtpKeyingMaterial) -> Result<()> {
        self.with(|ctx| {
            srtp::rekey_remote(ctx, remote);
            Ok(())
        })
    }

    /// Drops the keys after a failed handshake: nothing goes out or comes
    /// in until a newer handshake gives new ones.
    fn clear(&self) {
        let mut state = lock(&self.0);
        if matches!(*state, KeyState::Keyed(_)) {
            *state = KeyState::Waiting;
        }
    }

    /// Drops the keys until a handshake asked for this stream revives it.
    fn give_up(&self) {
        *lock(&self.0) = KeyState::GivenUp;
    }

    /// Lets a handshake key a given-up stream again.
    fn revive(&self) {
        let mut state = lock(&self.0);
        if matches!(*state, KeyState::GivenUp) {
            *state = KeyState::Waiting;
        }
    }

    fn given_up(&self) -> bool {
        matches!(*lock(&self.0), KeyState::GivenUp)
    }

    /// Keys a finished handshake gave: the first set starts the context;
    /// a later one replaces ours, and the peer's goes in next to its last
    /// proven key until it proves itself. A stream given up stays so.
    fn install(&self, keys: &ExportedKeys) {
        let mut state = lock(&self.0);
        match &mut *state {
            KeyState::Keyed(ctx) => {
                srtp::rekey_local(ctx, &keys.local);
                srtp::rekey_remote(ctx, &keys.remote);
            }
            KeyState::Waiting => {
                *state = KeyState::Keyed(Box::new(srtp::create_context(&keys.local, &keys.remote)));
            }
            KeyState::GivenUp => {}
        }
    }
}

struct Shared {
    srtp: Arc<StreamKeys>,
    stats: Mutex<MediaStats>,
    send: Mutex<RtpSendStats>,
    recv: Mutex<RecvState>,
    muted: AtomicBool,
}

struct VideoShared {
    srtp: Arc<StreamKeys>,
    ssrc: u32,
    payload_type: u8,
    remote_ssrc: Mutex<Option<u32>>,
    keyframe_requested: AtomicBool,
}

impl VideoShared {
    fn take_feedback(&self, blocks: &[rtcp::RtcpBlock]) {
        let asked = blocks.iter().any(|block| match block {
            rtcp::RtcpBlock::PictureLoss { media, .. } => *media == self.ssrc,
            rtcp::RtcpBlock::FullIntraRequest { targets, .. } => targets.contains(&self.ssrc),
            _ => false,
        });
        if asked {
            self.keyframe_requested.store(true, Ordering::Relaxed);
        }
    }
}

struct VideoRx {
    shared: Arc<VideoShared>,
    depacketizer: Depacketizer,
    sink: Box<dyn VideoSink>,
    last_pli: Option<time::Instant>,
}

impl VideoRx {
    async fn receive(&mut self, path: &Path, shared: &Shared, data: &[u8]) {
        let plain = self.shared.srtp.unprotect(data);
        let Some(plain) = plain.ok().filter(|p| p.len() >= rtp::RTP_HEADER_SIZE) else {
            lock(&shared.stats).rejected += 1;
            return;
        };
        let ssrc = u32::from_be_bytes([plain[8], plain[9], plain[10], plain[11]]);
        let previous = lock(&self.shared.remote_ssrc).replace(ssrc);
        if previous.is_some_and(|p| p != ssrc) {
            self.depacketizer = Depacketizer::new();
        }
        let out = self.depacketizer.push_packet(&plain);
        {
            let mut stats = lock(&shared.stats);
            stats.video_packets_received += 1;
            stats.video_frames_received += out.frames.len() as u64;
            stats.video_frames_dropped = self.depacketizer.stats().dropped_frames;
        }
        for frame in out.frames {
            self.sink.show(frame);
        }
        if out.keyframe_needed {
            self.send_pli(path, shared).await;
        }
    }

    async fn send_pli(&mut self, path: &Path, shared: &Shared) {
        let now = time::Instant::now();
        if self
            .last_pli
            .is_some_and(|sent| now.duration_since(sent) < MIN_PLI_INTERVAL)
        {
            return;
        }
        let Some(media) = *lock(&self.shared.remote_ssrc) else {
            return;
        };
        let pli = rtcp::build_pli(self.shared.ssrc, media);
        let protected = self.shared.srtp.protect_rtcp(&pli);
        if let Ok(protected) = protected
            && path.send(&protected).await
        {
            self.last_pli = Some(now);
            lock(&shared.stats).pli_sent += 1;
        }
    }
}

#[derive(Default)]
struct RecvState {
    stats: RtpRecvStats,
    remote_ssrc: u32,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

type TapSender = mpsc::Sender<(Vec<u8>, SocketAddr)>;

/// What a path's DTLS driver is asked to do, besides reading records.
enum DtlsControl {
    /// Run association `generation` with these params, replacing any.
    Start(u64, DtlsParams),
    /// The path moved: send the running handshake's last flight again now
    /// instead of waiting out the retransmit timer.
    Resend,
    /// The stream is given up: drop the running association.
    Stop,
}

/// Where association `generation` of a path is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DtlsState {
    generation: u64,
    security: Security,
}

/// A path's line to its DTLS driver.
struct DtlsLink {
    /// Records from the far end, stamped with the newest generation asked
    /// for when they came, so the driver drops what came for an older one.
    records: mpsc::Sender<(u64, Vec<u8>)>,
    control: mpsc::UnboundedSender<DtlsControl>,
    /// The newest generation asked for.
    generation: Mutex<u64>,
    state: watch::Sender<DtlsState>,
}

impl DtlsLink {
    fn newest(&self) -> u64 {
        *lock(&self.generation)
    }

    /// Asks for a new association. The state says it is handshaking
    /// before the driver can hear of it, so nothing it reports is lost.
    fn start(&self, params: DtlsParams) -> Result<()> {
        let mut generation = lock(&self.generation);
        *generation += 1;
        self.state.send_replace(DtlsState {
            generation: *generation,
            security: Security::Handshaking,
        });
        self.control
            .send(DtlsControl::Start(*generation, params))
            .map_err(|_| anyhow::anyhow!("the session has stopped"))
    }

    /// Runs `apply` and reports `security`, only when `generation` is the
    /// newest, all under the generation lock, so a stop or a newer start
    /// can't slip in between and see its keys undone. Lock order is the
    /// generation lock, then the watch; nothing takes them the other way.
    fn settle_newest(&self, generation: u64, security: Security, apply: impl FnOnce()) {
        let newest = lock(&self.generation);
        if generation == *newest {
            apply();
            self.state.send_replace(DtlsState {
                generation,
                security,
            });
        }
    }

    /// Gives the stream up: no association runs and none reports, until a
    /// new one is asked for.
    fn stop(&self) {
        let mut generation = lock(&self.generation);
        *generation += 1;
        self.state.send_replace(DtlsState {
            generation: *generation,
            security: Security::Failed("the stream was given up".into()),
        });
        self.control.send(DtlsControl::Stop).ok();
    }
}

/// One socket's far end: where media goes, who answers the peer's checks,
/// and, while ICE restarts, where STUN replies are handed over.
struct Path {
    socket: Arc<UdpSocket>,
    remote: Mutex<SocketAddr>,
    ice: Mutex<Option<Arc<IceAgent>>>,
    restart: Mutex<Option<Restart>>,
    restarts: std::sync::atomic::AtomicU64,
    /// `None` when the path's keys came in the SDP.
    dtls: Option<DtlsLink>,
}

/// The ICE restart running on a path; a newer one replaces it.
struct Restart {
    id: u64,
    tap: TapSender,
    /// The far end's new candidates, whose media is let in (SRTP still has
    /// to authenticate it) before the switch.
    moving_to: Vec<SocketAddr>,
}

impl Path {
    fn new(
        socket: Arc<UdpSocket>,
        remote: SocketAddr,
        ice: Option<IceAgent>,
        dtls: Option<DtlsLink>,
    ) -> Arc<Self> {
        Arc::new(Self {
            socket,
            remote: Mutex::new(remote),
            ice: Mutex::new(ice.map(Arc::new)),
            restart: Mutex::new(None),
            restarts: std::sync::atomic::AtomicU64::new(0),
            dtls,
        })
    }

    /// A path for `keying`, with its DTLS driver started (into `tasks`)
    /// when the keys come from a handshake. The driver keys `keys` and
    /// counts into `shared`.
    fn start(
        socket: Arc<UdpSocket>,
        remote: SocketAddr,
        ice: Option<IceAgent>,
        keying: &Keying,
        (keys, shared): (Vec<Arc<StreamKeys>>, Arc<Shared>),
        tasks: &mut Vec<JoinHandle<()>>,
    ) -> Arc<Self> {
        let Keying::Dtls(params) = keying else {
            return Self::new(socket, remote, ice, None);
        };
        let (records, inbox) = mpsc::channel(DTLS_INBOX_CAPACITY);
        let (control, control_inbox) = mpsc::unbounded_channel();
        control.send(DtlsControl::Start(0, params.clone())).ok();
        let (state, _) = watch::channel(DtlsState {
            generation: 0,
            security: Security::Handshaking,
        });
        let path = Self::new(
            socket,
            remote,
            ice,
            Some(DtlsLink {
                records,
                control,
                generation: Mutex::new(0),
                state,
            }),
        );
        tasks.push(tokio::spawn(dtls_loop(
            path.clone(),
            (inbox, control_inbox),
            keys,
            shared,
        )));
        path
    }

    /// Whether media from `from` belongs to this path.
    fn is_peer(&self, from: SocketAddr) -> bool {
        from == self.remote()
            || lock(&self.restart)
                .as_ref()
                .is_some_and(|r| r.moving_to.contains(&from))
    }

    fn remote(&self) -> SocketAddr {
        *lock(&self.remote)
    }

    async fn send(&self, data: &[u8]) -> bool {
        self.socket.send_to(data, self.remote()).await.is_ok()
    }

    /// Hands a STUN reply to a running ICE restart; false when none runs.
    fn tapped(&self, data: &[u8], from: SocketAddr) -> bool {
        lock(&self.restart)
            .as_ref()
            .is_some_and(|r| r.tap.try_send((data.to_vec(), from)).is_ok())
    }
}

/// Ends a path's ICE restart `1` however it ends, unless a newer one
/// replaced it meanwhile.
struct TapGuard<'a>(&'a Path, u64);

impl Drop for TapGuard<'_> {
    fn drop(&mut self) {
        let mut restart = lock(&self.0.restart);
        if restart.as_ref().is_some_and(|r| r.id == self.1) {
            restart.take();
        }
    }
}

/// Which stream of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Audio,
    Video,
}

/// Moves a running session's far end, as a renegotiation asks: new
/// candidates and ICE credentials, or a new peer key. Sources, sinks,
/// SSRCs and our own key stay as they are. Cheap to clone, and usable
/// without holding the [`MediaSession`].
#[derive(Clone)]
pub struct FarEnd {
    audio: Arc<Path>,
    shared: Arc<Shared>,
    video: Option<(Arc<Path>, Arc<VideoShared>)>,
}

impl std::fmt::Debug for FarEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FarEnd")
            .field("video", &self.video.is_some())
            .finish_non_exhaustive()
    }
}

impl FarEnd {
    fn path(&self, stream: Stream) -> Result<&Arc<Path>> {
        match (stream, &self.video) {
            (Stream::Audio, _) => Ok(&self.audio),
            (Stream::Video, Some((path, _))) if Arc::ptr_eq(path, &self.audio) => {
                bail!("video shares the audio socket; move the audio stream instead")
            }
            (Stream::Video, Some((path, _))) => Ok(path),
            (Stream::Video, None) => bail!("the session has no video"),
        }
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    /// Where `stream` sends now.
    pub fn remote_addr(&self, stream: Stream) -> Result<SocketAddr> {
        Ok(self.path(stream)?.remote())
    }

    /// Runs `agent`'s checks against `candidates` on the stream's socket
    /// while media keeps flowing on the old path. On success the stream
    /// sends to the pair that answered and `agent` answers the peer's
    /// checks from then on; on failure nothing changes. A newer restart on
    /// the same stream replaces a running one, which then fails without
    /// touching the path, so the newest offer's restart wins.
    pub async fn restart_ice(
        &self,
        stream: Stream,
        agent: IceAgent,
        candidates: &[IceCandidate],
    ) -> Result<SocketAddr> {
        let path = self.path(stream)?;
        let (tx, mut replies) = mpsc::channel(TAP_CAPACITY);
        let id = path.restarts.fetch_add(1, Ordering::Relaxed);
        let moving_to = candidates
            .iter()
            .filter(|c| c.transport == ice::Transport::Udp)
            .filter_map(|c| {
                let ip: std::net::IpAddr = c.address.parse().ok()?;
                Some(SocketAddr::new(ip, c.port))
            })
            .collect();
        *lock(&path.restart) = Some(Restart {
            id,
            tap: tx,
            moving_to,
        });
        let _guard = TapGuard(path, id);
        let found = agent
            .check_connectivity_tapped(&path.socket, &mut replies, candidates)
            .await;
        let restart = lock(&path.restart);
        if !restart.as_ref().is_some_and(|r| r.id == id) {
            bail!("this ICE restart was cancelled or replaced");
        }
        let found = found?;
        *lock(&path.remote) = found.remote_addr;
        *lock(&path.ice) = Some(Arc::new(agent));
        drop(restart);
        if let Some(link) = &path.dtls {
            link.control.send(DtlsControl::Resend).ok();
        }
        Ok(found.remote_addr)
    }

    /// Stops `stream`'s running ICE restart, if any, at once: from now on
    /// it can't touch the path, whatever it was doing.
    pub fn cancel_restart(&self, stream: Stream) {
        if let Ok(path) = self.path(stream) {
            lock(&path.restart).take();
        }
    }

    /// The path `stream` runs on, shared with audio or not.
    fn carrier(&self, stream: Stream) -> Result<&Arc<Path>> {
        match (stream, &self.video) {
            (Stream::Audio, _) => Ok(&self.audio),
            (Stream::Video, Some((path, _))) => Ok(path),
            (Stream::Video, None) => bail!("the session has no video"),
        }
    }

    /// The path `stream` runs on when it is the stream's own: video on
    /// audio's socket has none.
    fn own_carrier(&self, stream: Stream) -> Option<&Arc<Path>> {
        let path = self.carrier(stream).ok()?;
        (stream == Stream::Audio || !Arc::ptr_eq(path, &self.audio)).then_some(path)
    }

    /// Decrypts what the peer sends on `stream` with `remote_key` from now
    /// on; packets under the old key are rejected. Only for SDES keys.
    pub fn rekey(&self, stream: Stream, remote_key: &SrtpKeyingMaterial) -> Result<()> {
        if self.carrier(stream)?.dtls.is_some() {
            bail!("this stream's keys come from DTLS, not the SDP");
        }
        self.keys(stream)?.rekey_remote(remote_key)
    }

    /// Drops `stream`'s keys and stops its DTLS, so nothing goes out or
    /// comes in on it and no handshake still running brings keys back, as
    /// when a renegotiation asks for keys the stream can't switch to.
    /// Video on audio's socket only loses its own keys; audio's handshake
    /// goes on, and its keys never reach video again. Otherwise only
    /// [`Self::rehandshake`] on the stream brings keys back.
    pub fn drop_keys(&self, stream: Stream) -> Result<()> {
        let keys = self.keys(stream)?;
        if let Some(link) = self.own_carrier(stream).and_then(|path| path.dtls.as_ref()) {
            link.stop();
        }
        keys.give_up();
        Ok(())
    }

    fn keys(&self, stream: Stream) -> Result<&StreamKeys> {
        match (stream, &self.video) {
            (Stream::Audio, _) => Ok(&self.shared.srtp),
            (Stream::Video, Some((_, video))) => Ok(&video.srtp),
            (Stream::Video, None) => bail!("the session has no video"),
        }
    }

    /// Starts a new DTLS association on `stream`'s path, as a renegotiation
    /// with a new fingerprint or role asks. Media goes on under the current
    /// keys until the new handshake gives new ones; if it fails, the path's
    /// keys are dropped. [`Self::secured`] tells how it went. Refused for
    /// video on audio's socket once [`Self::drop_keys`] gave it up.
    pub fn rehandshake(&self, stream: Stream, params: DtlsParams) -> Result<()> {
        let keys = self.keys(stream)?;
        let link = self
            .carrier(stream)?
            .dtls
            .as_ref()
            .context("this stream's keys came in the SDP, not from DTLS")?;
        match self.own_carrier(stream) {
            Some(_) => keys.revive(),
            None if keys.given_up() => bail!("video on audio's socket was given up"),
            None => {}
        }
        link.start(params)
    }

    /// Where `stream`'s keys are now.
    pub fn security(&self, stream: Stream) -> Result<Security> {
        Ok(match &self.carrier(stream)?.dtls {
            Some(link) => link.state.borrow().security.clone(),
            None => Security::Secured,
        })
    }

    /// Waits until `stream`'s keys are lost for good: the newest handshake
    /// asked for failed, whenever it was asked for, so a call can watch one
    /// place for the life of the stream. Returns why; never returns for
    /// SDES keys, for video on audio's socket (audio's watch covers it),
    /// nor once the session stopped. Every state written is the newest
    /// generation's, so the wait reads the state alone and never takes
    /// the generation lock inside the watch's.
    pub async fn lost(&self, stream: Stream) -> String {
        let Some(link) = self.own_carrier(stream).and_then(|path| path.dtls.as_ref()) else {
            return std::future::pending().await;
        };
        let mut state = link.state.subscribe();
        let failed = state
            .wait_for(|s| matches!(s.security, Security::Failed(_)))
            .await
            .map(|s| s.security.clone());
        match failed {
            Ok(Security::Failed(reason)) => reason,
            _ => std::future::pending().await,
        }
    }

    /// Waits until the newest handshake asked for on `stream` settles: at
    /// once for SDES keys. Fails when that handshake does, as when the far
    /// end's certificate doesn't match its fingerprint; what an older one
    /// did doesn't count. A newer handshake asked for meanwhile reports on
    /// its own, so this one returns.
    pub async fn secured(&self, stream: Stream) -> Result<()> {
        let Some(link) = &self.carrier(stream)?.dtls else {
            return Ok(());
        };
        let target = link.newest();
        let mut state = link.state.subscribe();
        let settled = state
            .wait_for(|s| {
                s.generation > target
                    || (s.generation == target && s.security != Security::Handshaking)
            })
            .await
            .map_err(|_| anyhow::anyhow!("the session has stopped"))?
            .clone();
        match settled.security {
            Security::Failed(reason) if settled.generation == target => bail!("{reason}"),
            _ => Ok(()),
        }
    }
}

/// A running audio stream. Dropping it stops the stream.
pub struct MediaSession {
    shared: Arc<Shared>,
    local_addr: SocketAddr,
    tasks: Vec<JoinHandle<()>>,
    far_end: FarEnd,
}

impl std::fmt::Debug for MediaSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaSession")
            .field("local_addr", &self.local_addr)
            .field("muted", &self.is_muted())
            .finish_non_exhaustive()
    }
}

impl MediaSession {
    /// Starts sending and receiving. Must be called inside a Tokio runtime.
    pub fn start(
        config: SessionConfig,
        source: Box<dyn AudioSource>,
        sink: Box<dyn AudioSink>,
    ) -> Result<Self> {
        let local_addr = config
            .socket
            .local_addr()
            .context("media socket has no local address")?;
        let ssrc = config.ssrc.map_or_else(random_ssrc, Ok)?;
        let audio_keys = Arc::new(StreamKeys::new(&config.keying));
        let shared = Arc::new(Shared {
            srtp: audio_keys.clone(),
            stats: Mutex::new(MediaStats::default()),
            send: Mutex::new(RtpSendStats {
                ssrc,
                ..RtpSendStats::default()
            }),
            recv: Mutex::new(RecvState::default()),
            muted: AtomicBool::new(false),
        });
        let mut tasks = Vec::new();
        let mut audio_carries = vec![audio_keys];
        let mut video_parts = None;
        if let Some(video) = config.video {
            if video.payload_type == rtp::PT_PCMU {
                anyhow::bail!("video can't use the audio payload type");
            }
            let same_keying = matches!(
                (&config.keying, &video.keying),
                (Keying::Sdes { .. }, Keying::Sdes { .. }) | (Keying::Dtls(_), Keying::Dtls(_))
            );
            if video.transport.is_none() && !same_keying {
                anyhow::bail!("video on the audio socket has to key the way audio does");
            }
            let packetizer = Packetizer::new(
                video.ssrc.map_or_else(random_ssrc, Ok)?,
                video.payload_type,
                video.mtu,
                video.wrapping.clone(),
            )?;
            let video_keys = Arc::new(StreamKeys::new(&video.keying));
            if video.transport.is_none() {
                audio_carries.push(video_keys.clone());
            }
            video_parts = Some((video, packetizer, video_keys));
        }
        let audio_path = Path::start(
            config.socket,
            config.remote_addr,
            config.ice,
            &config.keying,
            (audio_carries, shared.clone()),
            &mut tasks,
        );
        tasks.push(tokio::spawn(send_loop(
            audio_path.clone(),
            shared.clone(),
            ssrc,
            source,
        )));
        tasks.push(tokio::spawn(rtcp_loop(audio_path.clone(), shared.clone())));
        let mut video_on_audio_socket = None;
        let mut far_video = None;
        if let Some((video, packetizer, video_keys)) = video_parts {
            let video_shared = Arc::new(VideoShared {
                srtp: video_keys.clone(),
                ssrc: packetizer.ssrc(),
                payload_type: video.payload_type,
                remote_ssrc: Mutex::new(None),
                keyframe_requested: AtomicBool::new(false),
            });
            let rx = VideoRx {
                shared: video_shared.clone(),
                depacketizer: Depacketizer::new(),
                sink: video.sink,
                last_pli: None,
            };
            let path = match video.transport {
                Some(transport) => {
                    let path = Path::start(
                        transport.socket,
                        transport.remote_addr,
                        transport.ice,
                        &video.keying,
                        (vec![video_keys], shared.clone()),
                        &mut tasks,
                    );
                    tasks.push(tokio::spawn(recv_loop(
                        path.clone(),
                        shared.clone(),
                        None,
                        Some(rx),
                    )));
                    path
                }
                None => {
                    video_on_audio_socket = Some(rx);
                    audio_path.clone()
                }
            };
            tasks.push(tokio::spawn(video_send_loop(
                path.clone(),
                shared.clone(),
                video_shared.clone(),
                packetizer,
                video.source,
            )));
            far_video = Some((path, video_shared));
        }
        tasks.push(tokio::spawn(recv_loop(
            audio_path.clone(),
            shared.clone(),
            Some(sink),
            video_on_audio_socket,
        )));
        Ok(Self {
            far_end: FarEnd {
                audio: audio_path,
                shared: shared.clone(),
                video: far_video,
            },
            shared,
            local_addr,
            tasks,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// A handle that moves this session's far end after a renegotiation.
    pub fn far_end(&self) -> FarEnd {
        self.far_end.clone()
    }

    /// Muting keeps sending, but silence: the peer keeps a steady stream and
    /// the path stays open.
    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> MediaStats {
        *lock(&self.shared.stats)
    }

    /// Stops both directions and returns the final counters.
    pub async fn stop(mut self) -> MediaStats {
        for task in self.tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
        self.stats()
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn random_ssrc() -> Result<u32> {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness for SSRC: {e}"))?;
    Ok(u32::from_be_bytes(bytes))
}

#[derive(Debug, PartialEq, Eq)]
enum Datagram {
    Stun,
    Dtls,
    Rtp,
    Rtcp,
    Other,
}

/// RFC 7983 first-byte ranges, then RFC 5761 to tell RTCP from RTP.
fn classify(data: &[u8]) -> Datagram {
    match data {
        [0..=3, ..] => Datagram::Stun,
        [20..=63, ..] => Datagram::Dtls,
        [128..=191, second, ..] if (192..=223).contains(second) => Datagram::Rtcp,
        [128..=191, _, ..] => Datagram::Rtp,
        _ => Datagram::Other,
    }
}

fn encode_frame(frame: Option<Vec<i16>>) -> Vec<u8> {
    let Some(samples) = frame else {
        return rtp::silence_payload();
    };
    let mut payload: Vec<u8> = samples.iter().map(|&s| rtp::linear_to_ulaw(s)).collect();
    payload.resize(rtp::SAMPLES_PER_PACKET, rtp::silence_payload()[0]);
    payload
}

async fn send_loop(
    path: Arc<Path>,
    shared: Arc<Shared>,
    ssrc: u32,
    mut source: Box<dyn AudioSource>,
) {
    let mut seq: u16 = 0;
    let mut timestamp: u32 = 0;
    let mut interval = time::interval(FRAME_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let frame = source.next_frame();
        let payload = if shared.muted.load(Ordering::Relaxed) {
            rtp::silence_payload()
        } else {
            encode_frame(frame)
        };
        let packet = rtp::encode(rtp::PT_PCMU, seq, timestamp, ssrc, &payload);
        let protected = shared.srtp.protect(&packet);
        if let Ok(protected) = protected
            && path.send(&protected).await
        {
            lock(&shared.stats).packets_sent += 1;
            let mut send = lock(&shared.send);
            send.packets_sent = send.packets_sent.wrapping_add(1);
            send.bytes_sent = send.bytes_sent.wrapping_add(payload.len() as u32);
            send.last_rtp_timestamp = timestamp;
        }
        seq = seq.wrapping_add(1);
        timestamp = timestamp.wrapping_add(rtp::TIMESTAMP_INCREMENT);
    }
}

async fn video_send_loop(
    path: Arc<Path>,
    shared: Arc<Shared>,
    video: Arc<VideoShared>,
    mut packetizer: Packetizer,
    mut source: Box<dyn VideoSource>,
) {
    let mut interval = time::interval(VIDEO_POLL_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        if video.keyframe_requested.swap(false, Ordering::Relaxed) {
            source.request_keyframe();
            lock(&shared.stats).keyframe_requests += 1;
        }
        let Some(frame) = source.next_access_unit() else {
            continue;
        };
        let nals = video::split_annex_b(&frame.annex_b);
        for packet in packetizer.packetize(&nals, frame.timestamp) {
            let protected = video.srtp.protect(&packet);
            if let Ok(protected) = protected
                && path.send(&protected).await
            {
                lock(&shared.stats).video_packets_sent += 1;
            }
        }
    }
}

async fn rtcp_loop(path: Arc<Path>, shared: Arc<Shared>) {
    let mut interval = time::interval(RTCP_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    interval.tick().await;
    loop {
        interval.tick().await;
        let report = {
            let send = lock(&shared.send).clone();
            let recv = lock(&shared.recv);
            rtcp::build_sender_report(&send, &recv.stats, recv.remote_ssrc, RTCP_CNAME)
        };
        let protected = shared.srtp.protect_rtcp(&report);
        if let Ok(protected) = protected
            && path.send(&protected).await
        {
            lock(&shared.stats).rtcp_sent += 1;
        }
    }
}

async fn recv_loop(
    path: Arc<Path>,
    shared: Arc<Shared>,
    mut audio: Option<Box<dyn AudioSink>>,
    mut video: Option<VideoRx>,
) {
    let mut buf = [0u8; RECV_BUFFER_LEN];
    loop {
        let Ok((len, from)) = path.socket.recv_from(&mut buf).await else {
            time::sleep(FRAME_INTERVAL).await;
            continue;
        };
        let data = &buf[..len];
        match classify(data) {
            Datagram::Stun if ice::is_stun_response(data) && path.tapped(data, from) => {}
            Datagram::Stun => {
                let agent = lock(&path.ice).clone();
                let answered = match agent {
                    Some(agent) => agent.handle_stun_request(&path.socket, data, from).await,
                    None => None,
                };
                let mut stats = lock(&shared.stats);
                if answered.is_some() {
                    stats.stun_answered += 1;
                } else {
                    stats.ignored += 1;
                }
            }
            Datagram::Dtls if path.is_peer(from) => {
                let queued = path.dtls.as_ref().is_some_and(|link| {
                    link.records
                        .try_send((link.newest(), data.to_vec()))
                        .is_ok()
                });
                if !queued {
                    lock(&shared.stats).ignored += 1;
                }
            }
            Datagram::Rtp if path.is_peer(from) => {
                let payload_type = data[1] & RTP_PAYLOAD_TYPE_MASK;
                match (&mut video, &mut audio) {
                    (Some(video), _) if video.shared.payload_type == payload_type => {
                        video.receive(&path, &shared, data).await;
                    }
                    (_, Some(sink)) => receive_audio(&shared, sink.as_mut(), data),
                    _ => lock(&shared.stats).ignored += 1,
                }
            }
            Datagram::Rtcp if path.is_peer(from) => {
                let report = audio
                    .as_ref()
                    .and_then(|_| shared.srtp.unprotect_rtcp(data).ok())
                    .or_else(|| video.as_ref()?.shared.srtp.unprotect_rtcp(data).ok());
                match report {
                    Some(report) => {
                        let blocks = rtcp::parse_rtcp(&report);
                        if let Some(video) = &video {
                            video.shared.take_feedback(&blocks);
                        }
                        lock(&shared.stats).rtcp_received += 1;
                    }
                    None => lock(&shared.stats).rejected += 1,
                }
            }
            _ => lock(&shared.stats).ignored += 1,
        }
    }
}

/// The association a path's driver runs now.
struct Running {
    generation: u64,
    params: DtlsParams,
    /// `None` once it failed, or once it broke after giving keys, which
    /// stay in use.
    association: Option<Association>,
    /// It gave keys.
    keyed: bool,
    /// It was started over once after a protocol failure.
    retried: bool,
    /// What it sent last, to send again when the path moves.
    last_flight: Vec<Vec<u8>>,
    wake_at: Option<std::time::Instant>,
    /// A client waiting out [`DTLS_RESTART_QUIET`] before it starts.
    pending: bool,
    /// As server, the random of the ClientHello it is answering.
    client_random: Option<[u8; 32]>,
    /// When it fails unless it has keys: [`crate::dtls::HANDSHAKE_TIMEOUT`]
    /// after it was asked for, retries included. Ours, as `dimpl`'s own
    /// timer starts only once a server hears a ClientHello.
    give_up_at: std::time::Instant,
}

impl Running {
    /// The first association of a path starts at once; a later client one
    /// waits out [`DTLS_RESTART_QUIET`].
    fn start(
        generation: u64,
        params: DtlsParams,
    ) -> (Self, Result<crate::dtls::Progress, Failure>) {
        let mut running = Self {
            generation,
            params,
            association: None,
            keyed: false,
            retried: false,
            last_flight: Vec::new(),
            wake_at: None,
            pending: false,
            client_random: None,
            give_up_at: std::time::Instant::now() + crate::dtls::HANDSHAKE_TIMEOUT,
        };
        let started = if generation == 0 {
            running.fresh()
        } else {
            running.restart()
        };
        (running, started)
    }

    /// Starts over: at once for a server, after [`DTLS_RESTART_QUIET`] for
    /// a client.
    fn restart(&mut self) -> Result<crate::dtls::Progress, Failure> {
        self.association = None;
        self.last_flight.clear();
        self.client_random = None;
        if self.params.role == crate::dtls::DtlsRole::Server {
            return self.fresh();
        }
        self.pending = true;
        Ok(crate::dtls::Progress {
            wake_at: Some(std::time::Instant::now() + DTLS_RESTART_QUIET),
            ..Default::default()
        })
    }

    fn fresh(&mut self) -> Result<crate::dtls::Progress, Failure> {
        let now = std::time::Instant::now();
        let mut association =
            Association::new(&self.params, now).map_err(|e| Failure::Protocol(e.to_string()))?;
        let started = association.start(now);
        self.association = Some(association);
        started
    }

    fn handshaking(&self) -> bool {
        self.association.is_some() && !self.keyed
    }
}

/// Drives one path's DTLS: records from the far end, retransmit timers,
/// and the associations asked for, the first at start and later ones by a
/// renegotiation, each with its generation. Only the newest generation
/// keys the path and reports; records that came for an older one are
/// dropped. A protocol failure before keys, which one forged record can
/// cause, starts the association over once. As server, a ClientHello with
/// a new random before keys means the client started over, so the server
/// does too, which uses up the same one retry. A timeout isn't retried,
/// and no association goes past [`crate::dtls::HANDSHAKE_TIMEOUT`] without
/// keys. A failure that stands drops the path's keys, so nothing goes out
/// under keys a superseded or failed handshake left. Once keyed, a broken
/// association leaves its keys in use.
async fn dtls_loop(
    path: Arc<Path>,
    (mut records, mut control): (
        mpsc::Receiver<(u64, Vec<u8>)>,
        mpsc::UnboundedReceiver<DtlsControl>,
    ),
    keys: Vec<Arc<StreamKeys>>,
    shared: Arc<Shared>,
) {
    let driver = Driver {
        path: &path,
        keys: &keys,
        shared: &shared,
    };
    let Some(link) = path.dtls.as_ref() else {
        return;
    };
    let mut running: Option<Running> = None;
    loop {
        let idle = time::Instant::now() + DTLS_IDLE;
        let deadline = running
            .as_ref()
            .and_then(|r| {
                let give_up =
                    (!r.keyed && (r.association.is_some() || r.pending)).then_some(r.give_up_at);
                r.wake_at.into_iter().chain(give_up).min()
            })
            .map_or(idle, time::Instant::from_std);
        let progress = tokio::select! {
            command = control.recv() => match command {
                None => return,
                Some(DtlsControl::Start(generation, params)) => {
                    let (fresh, started) = Running::start(generation, params);
                    running = Some(fresh);
                    started
                }
                Some(DtlsControl::Stop) => {
                    running = None;
                    continue;
                }
                Some(DtlsControl::Resend) => {
                    if let Some(current) = running.as_ref().filter(|r| r.handshaking()) {
                        for record in &current.last_flight {
                            path.send(record).await;
                        }
                    }
                    continue;
                }
            },
            record = records.recv() => {
                let Some((stamp, record)) = record else { return };
                if running.as_ref().is_some_and(|r| stamp > r.generation) {
                    while let Ok(command) = control.try_recv() {
                        match command {
                            DtlsControl::Start(generation, params) => {
                                let (fresh, started) = Running::start(generation, params);
                                let current = running.insert(fresh);
                                driver.settle(link, current, started).await;
                            }
                            DtlsControl::Stop => running = None,
                            DtlsControl::Resend => {
                                if let Some(current) = running.as_ref().filter(|r| r.handshaking()) {
                                    for record in &current.last_flight {
                                        path.send(record).await;
                                    }
                                }
                            }
                        }
                    }
                }
                let Some(current) = running.as_mut().filter(|r| r.generation == stamp) else {
                    continue;
                };
                if let Some(random) = crate::dtls::client_hello_random(&record)
                    .filter(|_| current.params.role == crate::dtls::DtlsRole::Server)
                {
                    let restarted = current.client_random.is_some_and(|seen| seen != random);
                    if restarted && current.handshaking() && !current.retried {
                        current.retried = true;
                        lock(&shared.stats).dtls_retries += 1;
                        let started = current.fresh();
                        driver.settle(link, current, started).await;
                    }
                    current.client_random = Some(random);
                }
                let Some(association) = current.association.as_mut() else {
                    continue;
                };
                association.handle_packet(&record, std::time::Instant::now())
            }
            () = time::sleep_until(deadline) => {
                let Some(current) = running.as_mut() else { continue };
                let gave_up = !current.keyed
                    && (current.association.is_some() || current.pending)
                    && std::time::Instant::now() >= current.give_up_at;
                if gave_up {
                    current.pending = false;
                    let failed = Err(Failure::TimedOut(format!(
                        "the DTLS handshake took longer than {} s",
                        crate::dtls::HANDSHAKE_TIMEOUT.as_secs()
                    )));
                    driver.settle(link, current, failed).await;
                    continue;
                }
                if std::mem::take(&mut current.pending) {
                    let started = current.fresh();
                    driver.settle(link, current, started).await;
                    continue;
                }
                let Some(association) = current.association.as_mut() else {
                    current.wake_at = None;
                    continue;
                };
                association.handle_timeout(std::time::Instant::now())
            }
        };
        if let Some(current) = running.as_mut() {
            driver.settle(link, current, progress).await;
        }
    }
}

/// What a path's DTLS driver acts on.
struct Driver<'a> {
    path: &'a Path,
    keys: &'a [Arc<StreamKeys>],
    shared: &'a Shared,
}

impl Driver<'_> {
    /// Acts on what driving `current` gave, starting it over once after a
    /// protocol failure before keys.
    async fn settle(
        &self,
        link: &DtlsLink,
        current: &mut Running,
        mut progress: Result<crate::dtls::Progress, Failure>,
    ) {
        let (path, keys) = (self.path, self.keys);
        loop {
            match progress {
                Ok(done) => {
                    for record in &done.send {
                        path.send(record).await;
                    }
                    if !done.send.is_empty() {
                        current.last_flight = done.send;
                    }
                    current.wake_at = done.wake_at;
                    if let Some(exported) = &done.keys {
                        current.keyed = true;
                        link.settle_newest(current.generation, Security::Secured, || {
                            for stream in keys {
                                stream.install(exported);
                            }
                        });
                    }
                    return;
                }
                Err(_) if current.keyed => {
                    current.association = None;
                    current.wake_at = None;
                    return;
                }
                Err(Failure::Protocol(_)) if !current.retried => {
                    current.retried = true;
                    lock(&self.shared.stats).dtls_retries += 1;
                    progress = current.restart();
                }
                Err(failure) => {
                    current.association = None;
                    current.wake_at = None;
                    let reason = Security::Failed(failure.to_string());
                    link.settle_newest(current.generation, reason, || {
                        for stream in keys {
                            stream.clear();
                        }
                    });
                    return;
                }
            }
        }
    }
}

fn receive_audio(shared: &Shared, sink: &mut dyn AudioSink, data: &[u8]) {
    let plain = shared.srtp.unprotect(data);
    let packet = plain.and_then(|p| rtp::decode(&p));
    let Ok(packet) = packet else {
        lock(&shared.stats).rejected += 1;
        return;
    };
    lock(&shared.stats).packets_received += 1;
    {
        let mut recv = lock(&shared.recv);
        recv.remote_ssrc = packet.ssrc;
        recv.stats.packets_received = recv.stats.packets_received.wrapping_add(1);
        recv.stats.highest_seq = recv
            .stats
            .highest_seq
            .max(u32::from(packet.sequence_number));
    }
    if packet.payload_type == rtp::PT_PCMU {
        sink.play(
            packet
                .payload
                .iter()
                .map(|&b| rtp::ulaw_to_linear(b))
                .collect(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dtls::{DtlsIdentity, DtlsRole};
    use crate::ice::{CandidateType, IceCandidate, IceCredentials, Transport};
    use crate::video::AccessUnit;
    use tokio::sync::mpsc::Receiver;

    fn key(fill: u8) -> SrtpKeyingMaterial {
        SrtpKeyingMaterial {
            master_key: [fill; 16],
            master_salt: [fill.wrapping_add(1); 14],
            tag: 1,
        }
    }

    fn sdes(local: SrtpKeyingMaterial, remote: SrtpKeyingMaterial) -> Keying {
        Keying::Sdes { local, remote }
    }

    fn creds(ufrag: &str, pwd: &str) -> IceCredentials {
        IceCredentials {
            ufrag: ufrag.into(),
            pwd: pwd.into(),
        }
    }

    fn host(addr: SocketAddr) -> IceCandidate {
        IceCandidate {
            foundation: "1".into(),
            component: 1,
            transport: Transport::Udp,
            priority: 2_130_706_431,
            address: addr.ip().to_string(),
            port: addr.port(),
            candidate_type: CandidateType::Host,
            raddr: None,
            rport: None,
        }
    }

    async fn bind() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind"))
    }

    #[tokio::test]
    async fn audio_goes_out_with_the_ssrc_our_sdp_advertised() {
        const ADVERTISED: u32 = 0x5EED_CAFE;
        let (sock, peer) = (bind().await, bind().await);
        let session = MediaSession::start(
            SessionConfig {
                socket: sock,
                remote_addr: peer.local_addr().expect("peer address"),
                keying: sdes(key(0x11), key(0x22)),
                ice: None,
                video: None,
                ssrc: Some(ADVERTISED),
            },
            Box::new(ToneSource::default()),
            Box::new(NullSink),
        )
        .expect("starts");
        let mut buf = [0u8; 1500];
        let len = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (len, _) = peer.recv_from(&mut buf).await.expect("recv");
                if len >= 12 && buf[1] & 0x7F == rtp::PT_PCMU {
                    return len;
                }
            }
        })
        .await
        .expect("an RTP packet within 2 s");
        assert!(len >= 12);
        assert_eq!(
            u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            ADVERTISED
        );
        session.stop().await;
    }

    fn zero_crossings(frame: &[i16]) -> usize {
        frame
            .windows(2)
            .filter(|w| (w[0] < 0) != (w[1] < 0))
            .count()
    }

    fn rms(frame: &[i16]) -> f64 {
        let sum: f64 = frame.iter().map(|&s| f64::from(s).powi(2)).sum();
        (sum / frame.len() as f64).sqrt()
    }

    async fn next_frame(rx: &mut Receiver<Vec<i16>>) -> Vec<i16> {
        time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("a frame within 1 s")
            .expect("sink open")
    }

    struct Pair {
        a: MediaSession,
        b: MediaSession,
        heard_by_b: Receiver<Vec<i16>>,
        b_addr: SocketAddr,
        creds_a: IceCredentials,
        creds_b: IceCredentials,
    }

    /// Two agents run ICE against each other on loopback, then each starts
    /// a session on the path it found, keyed with the other side's SDES key.
    async fn call_over_ice() -> Pair {
        let (sock_a, sock_b) = (bind().await, bind().await);
        let (addr_a, addr_b) = (
            sock_a.local_addr().expect("a"),
            sock_b.local_addr().expect("b"),
        );
        let (creds_a, creds_b) = (
            creds("aaaa", "a-password-0123456789"),
            creds("bbbb", "b-password-0123456789"),
        );
        let agent_a = IceAgent::new(creds_a.clone(), creds_b.clone(), true).expect("agent a");
        let agent_b = IceAgent::new(creds_b.clone(), creds_a.clone(), false).expect("agent b");
        let (candidates_a, candidates_b) = ([host(addr_b)], [host(addr_a)]);
        let (found_a, found_b) = tokio::join!(
            agent_a.check_connectivity(&sock_a, &candidates_a),
            agent_b.check_connectivity(&sock_b, &candidates_b),
        );
        let (found_a, found_b) = (found_a.expect("a's check"), found_b.expect("b's check"));
        assert_eq!(found_a.remote_addr, addr_b);
        assert_eq!(found_b.remote_addr, addr_a);

        let (key_a, key_b) = (key(0x11), key(0x22));
        let a = MediaSession::start(
            SessionConfig {
                socket: sock_a,
                remote_addr: found_a.remote_addr,
                keying: sdes(key_a.clone(), key_b.clone()),
                ice: Some(agent_a),
                video: None,
                ssrc: None,
            },
            Box::new(ToneSource::default()),
            Box::new(NullSink),
        )
        .expect("a starts");
        let (sink, heard_by_b) = ChannelSink::new(256);
        let b = MediaSession::start(
            SessionConfig {
                socket: sock_b,
                remote_addr: found_b.remote_addr,
                keying: sdes(key_b, key_a),
                ice: Some(agent_b),
                video: None,
                ssrc: None,
            },
            Box::new(SilenceSource),
            Box::new(sink),
        )
        .expect("b starts");
        Pair {
            a,
            b,
            heard_by_b,
            b_addr: addr_b,
            creds_a,
            creds_b,
        }
    }

    #[tokio::test]
    async fn tone_sent_by_one_side_is_heard_at_the_other() {
        let mut pair = call_over_ice().await;
        let mut crossings = 0;
        let mut loudness = 0.0;
        const FRAMES: usize = 10;
        for _ in 0..FRAMES {
            let frame = next_frame(&mut pair.heard_by_b).await;
            assert_eq!(frame.len(), rtp::SAMPLES_PER_PACKET);
            crossings += zero_crossings(&frame);
            loudness += rms(&frame);
        }
        let per_frame = crossings as f64 / FRAMES as f64;
        assert!(
            (36.0..=44.0).contains(&per_frame),
            "1 kHz is ~40 crossings per 20 ms, got {per_frame}"
        );
        assert!(loudness / FRAMES as f64 > 10_000.0);
        assert_eq!(pair.b.stats().rejected, 0);
        pair.a.stop().await;
        pair.b.stop().await;
    }

    #[tokio::test]
    async fn muting_sends_silence_instead_of_the_tone() {
        let mut pair = call_over_ice().await;
        next_frame(&mut pair.heard_by_b).await;
        pair.a.set_muted(true);
        assert!(pair.a.is_muted());
        let mut silent_in_a_row = 0;
        for _ in 0..50 {
            let frame = next_frame(&mut pair.heard_by_b).await;
            if rms(&frame) < 100.0 {
                silent_in_a_row += 1;
                if silent_in_a_row == 5 {
                    break;
                }
            } else {
                silent_in_a_row = 0;
            }
        }
        assert_eq!(silent_in_a_row, 5, "five silent frames after muting");
        pair.a.set_muted(false);
        let mut loud = false;
        for _ in 0..50 {
            if rms(&next_frame(&mut pair.heard_by_b).await) > 10_000.0 {
                loud = true;
                break;
            }
        }
        assert!(loud, "the tone comes back after unmuting");
        pair.a.stop().await;
        pair.b.stop().await;
    }

    #[tokio::test]
    async fn stopping_ends_the_stream() {
        let mut pair = call_over_ice().await;
        next_frame(&mut pair.heard_by_b).await;
        let sent = pair.a.stop().await.packets_sent;
        assert!(sent > 0);
        time::sleep(FRAME_INTERVAL * 3).await;
        while pair.heard_by_b.try_recv().is_ok() {}
        time::sleep(FRAME_INTERVAL * 5).await;
        assert!(
            pair.heard_by_b.try_recv().is_err(),
            "nothing arrives after stop"
        );
        pair.b.stop().await;
    }

    #[tokio::test]
    async fn tampered_replayed_and_stranger_packets_are_dropped() {
        let (peer, sock_b) = (bind().await, bind().await);
        let peer_addr = peer.local_addr().expect("peer");
        let b_addr = sock_b.local_addr().expect("b");
        let (key_peer, key_b) = (key(0x33), key(0x44));
        let (sink, mut heard) = ChannelSink::new(16);
        let b = MediaSession::start(
            SessionConfig {
                socket: sock_b,
                remote_addr: peer_addr,
                keying: sdes(key_b.clone(), key_peer.clone()),
                ice: None,
                video: None,
                ssrc: None,
            },
            Box::new(SilenceSource),
            Box::new(sink),
        )
        .expect("b starts");

        let mut ctx = srtp::create_context(&key_peer, &key_b);
        let tone = encode_frame(ToneSource::default().next_frame());
        let genuine =
            srtp::protect(&mut ctx, &rtp::encode(rtp::PT_PCMU, 1, 0, 7, &tone)).expect("protects");
        peer.send_to(&genuine, b_addr).await.expect("send");
        next_frame(&mut heard).await;

        peer.send_to(&genuine, b_addr).await.expect("replay");
        let mut tampered = srtp::protect(&mut ctx, &rtp::encode(rtp::PT_PCMU, 2, 160, 7, &tone))
            .expect("protects");
        tampered[20] ^= 0x01;
        peer.send_to(&tampered, b_addr).await.expect("tampered");
        let stranger = bind().await;
        let third = srtp::protect(&mut ctx, &rtp::encode(rtp::PT_PCMU, 3, 320, 7, &tone))
            .expect("protects");
        stranger.send_to(&third, b_addr).await.expect("stranger");

        let deadline = time::Instant::now() + Duration::from_secs(1);
        while b.stats().rejected + b.stats().ignored < 3 && time::Instant::now() < deadline {
            time::sleep(Duration::from_millis(5)).await;
        }
        let stats = b.stop().await;
        assert_eq!(stats.packets_received, 1);
        assert_eq!(stats.rejected, 2, "replay and tampered");
        assert!(stats.ignored >= 1, "packet from an unselected address");
        assert!(
            heard.try_recv().is_err(),
            "nothing but the genuine frame was played"
        );
    }

    #[tokio::test]
    async fn answers_the_peers_ice_checks_during_the_call() {
        let pair = call_over_ice().await;
        let checker = bind().await;
        let agent = IceAgent::new(pair.creds_a.clone(), pair.creds_b.clone(), true).expect("agent");
        agent
            .check_connectivity(&checker, &[host(pair.b_addr)])
            .await
            .expect("the session answers a signed check");
        assert!(pair.b.stats().stun_answered >= 1);

        let wrong = IceAgent::new(
            pair.creds_a.clone(),
            creds("bbbb", "not-the-password-0000"),
            true,
        )
        .expect("agent");
        assert!(
            time::timeout(
                Duration::from_secs(3),
                wrong.check_connectivity(&checker, &[host(pair.b_addr)])
            )
            .await
            .map_or(true, |r| r.is_err()),
            "a check signed with the wrong password gets no valid answer"
        );
        pair.a.stop().await;
        pair.b.stop().await;
    }

    /// Answers every ICE check that reaches `socket`, until aborted.
    fn answer_checks(socket: Arc<UdpSocket>, agent: IceAgent) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut buf = [0u8; RECV_BUFFER_LEN];
            loop {
                let Ok((len, from)) = socket.recv_from(&mut buf).await else {
                    continue;
                };
                agent.handle_stun_request(&socket, &buf[..len], from).await;
            }
        })
    }

    #[tokio::test]
    async fn media_from_the_far_ends_new_address_plays_while_ice_restarts() {
        let (mut us, them, _, _) = connected().await;
        let far = us.session.far_end();
        them.stop().await;
        let moved = bind().await;
        let moved_addr = moved.local_addr().expect("moved");
        far.rekey(Stream::Audio, &key(0x55)).expect("rekeys");
        let (sink, _) = ChannelSink::new(16);
        let mute_to_checks = MediaSession::start(
            SessionConfig {
                socket: moved,
                remote_addr: us.addr,
                keying: sdes(key(0x55), us.key.clone()),
                ice: None,
                video: None,
                ssrc: None,
            },
            Box::new(ToneSource::new(660.0)),
            Box::new(sink),
        )
        .expect("far end starts");
        let agent = IceAgent::new(
            us.creds.clone(),
            creds("eeee", "e-password-0123456789"),
            true,
        )
        .expect("a");
        let restart = {
            let far = far.clone();
            tokio::spawn(async move {
                far.restart_ice(Stream::Audio, agent, &[host(moved_addr)])
                    .await
            })
        };
        hears_tone(&mut us.heard).await;
        assert!(restart.await.expect("task").is_err(), "nobody answered");
        mute_to_checks.stop().await;
        us.session.stop().await;
    }

    #[tokio::test]
    async fn the_newest_ice_restart_wins() {
        let (us, them, _, _) = connected().await;
        let far = us.session.far_end();
        let silent = bind().await;
        let silent_addr = silent.local_addr().expect("silent");
        let stale = IceAgent::new(
            us.creds.clone(),
            creds("ffff", "f-password-0123456789"),
            true,
        )
        .expect("a");
        let older = {
            let far = far.clone();
            tokio::spawn(async move {
                far.restart_ice(Stream::Audio, stale, &[host(silent_addr)])
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let moved = bind().await;
        let moved_addr = moved.local_addr().expect("moved");
        let moved_creds = creds("gggg", "g-password-0123456789");
        let responder = answer_checks(
            moved.clone(),
            IceAgent::new(moved_creds.clone(), us.creds.clone(), false).expect("g"),
        );
        let newer = IceAgent::new(us.creds.clone(), moved_creds, true).expect("a");
        let found = far
            .restart_ice(Stream::Audio, newer, &[host(moved_addr)])
            .await;
        assert_eq!(found.expect("newest restart"), moved_addr);
        assert!(older.await.expect("task").is_err(), "superseded");
        assert_eq!(far.remote_addr(Stream::Audio).expect("audio"), moved_addr);
        responder.abort();
        them.stop().await;
        us.session.stop().await;
    }

    #[tokio::test]
    async fn a_cancelled_restart_never_switches_the_path_even_when_its_check_succeeds() {
        let (us, them, _, _) = connected().await;
        let far = us.session.far_end();
        let path = far.remote_addr(Stream::Audio).expect("audio");
        let moved = bind().await;
        let moved_addr = moved.local_addr().expect("moved");
        let moved_creds = creds("hhhh", "h-password-0123456789");
        let (checked_tx, checked_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let responder = {
            let agent = IceAgent::new(moved_creds.clone(), us.creds.clone(), false).expect("h");
            let moved = moved.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; RECV_BUFFER_LEN];
                let (len, from) = moved.recv_from(&mut buf).await.expect("a check");
                checked_tx.send(()).ok();
                release_rx.await.ok();
                agent.handle_stun_request(&moved, &buf[..len], from).await;
            })
        };
        let agent = IceAgent::new(us.creds.clone(), moved_creds, true).expect("a");
        let restart = {
            let far = far.clone();
            tokio::spawn(async move {
                far.restart_ice(Stream::Audio, agent, &[host(moved_addr)])
                    .await
            })
        };
        checked_rx.await.expect("the check arrived");
        far.cancel_restart(Stream::Audio);
        release_tx.send(()).ok();
        assert!(restart.await.expect("task").is_err(), "cancelled");
        assert_eq!(far.remote_addr(Stream::Audio).expect("audio"), path);
        responder.abort();
        them.stop().await;
        us.session.stop().await;
    }

    #[tokio::test]
    async fn video_on_the_audio_socket_cannot_be_moved_on_its_own() {
        let (sock_a, sock_b) = (bind().await, bind().await);
        let remotes = (
            sock_b.local_addr().expect("b"),
            sock_a.local_addr().expect("a"),
        );
        let call = start_video_call((sock_a, sock_b), remotes, (None, None));
        let far = call.a.far_end();
        assert!(far.has_video());
        assert!(far.remote_addr(Stream::Video).is_err());
        far.rekey(Stream::Video, &key(0x77))
            .expect("video keys are its own");
        call.a.stop().await;
        call.b.stop().await;
    }

    /// Waits for a loud frame, skipping what was queued before.
    async fn hears_tone(rx: &mut Receiver<Vec<i16>>) {
        while rx.try_recv().is_ok() {}
        let deadline = time::Instant::now() + Duration::from_secs(3);
        loop {
            let frame = time::timeout_at(deadline, rx.recv())
                .await
                .expect("a loud frame within 3 s")
                .expect("sink open");
            if rms(&frame) > 10_000.0 {
                return;
            }
        }
    }

    struct Ours {
        session: MediaSession,
        heard: Receiver<Vec<i16>>,
        addr: SocketAddr,
        creds: IceCredentials,
        key: SrtpKeyingMaterial,
    }

    /// Our end of a call: a tone out, what it hears in a channel.
    fn our_end(
        socket: Arc<UdpSocket>,
        remote: SocketAddr,
        creds: IceCredentials,
        agent: IceAgent,
        remote_key: SrtpKeyingMaterial,
    ) -> Ours {
        let addr = socket.local_addr().expect("ours");
        let (sink, heard) = ChannelSink::new(256);
        let key = key(0x11);
        let session = MediaSession::start(
            SessionConfig {
                socket,
                remote_addr: remote,
                keying: sdes(key.clone(), remote_key),
                ice: Some(agent),
                video: None,
                ssrc: Some(0x5EED_CAFE),
            },
            Box::new(ToneSource::new(440.0)),
            Box::new(sink),
        )
        .expect("ours starts");
        Ours {
            session,
            heard,
            addr,
            creds,
            key,
        }
    }

    /// The far end of a call on `socket`: a tone out, what it hears in a
    /// channel.
    fn far_end(
        socket: Arc<UdpSocket>,
        remote: SocketAddr,
        agent: IceAgent,
        local_key: SrtpKeyingMaterial,
        remote_key: SrtpKeyingMaterial,
    ) -> (MediaSession, Receiver<Vec<i16>>) {
        let (sink, heard) = ChannelSink::new(256);
        let session = MediaSession::start(
            SessionConfig {
                socket,
                remote_addr: remote,
                keying: sdes(local_key, remote_key),
                ice: Some(agent),
                video: None,
                ssrc: None,
            },
            Box::new(ToneSource::new(660.0)),
            Box::new(sink),
        )
        .expect("far end starts");
        (session, heard)
    }

    /// Us and a far end that heard each other over ICE on loopback.
    async fn connected() -> (Ours, MediaSession, Receiver<Vec<i16>>, Arc<UdpSocket>) {
        let (ours, theirs) = (bind().await, bind().await);
        let (our_addr, their_addr) = (
            ours.local_addr().expect("a"),
            theirs.local_addr().expect("b"),
        );
        let (our_creds, their_creds) = (
            creds("aaaa", "a-password-0123456789"),
            creds("bbbb", "b-password-0123456789"),
        );
        let our_agent = IceAgent::new(our_creds.clone(), their_creds.clone(), true).expect("a");
        let their_agent = IceAgent::new(their_creds, our_creds.clone(), false).expect("b");
        let (to_them, to_us) = ([host(their_addr)], [host(our_addr)]);
        let (found, _) = tokio::join!(
            our_agent.check_connectivity(&ours, &to_them),
            their_agent.check_connectivity(&theirs, &to_us),
        );
        assert_eq!(found.expect("our check").remote_addr, their_addr);
        let mut us = our_end(ours, their_addr, our_creds, our_agent, key(0x22));
        let (them, mut heard_by_them) = far_end(
            theirs.clone(),
            our_addr,
            their_agent,
            key(0x22),
            us.key.clone(),
        );
        hears_tone(&mut us.heard).await;
        hears_tone(&mut heard_by_them).await;
        (us, them, heard_by_them, theirs)
    }

    #[tokio::test]
    async fn media_carries_on_after_the_far_end_moves_and_rekeys() {
        let (mut us, them, _, _) = connected().await;
        let far = us.session.far_end();
        let sent_before = us.session.stats().packets_sent;
        them.stop().await;

        let moved = bind().await;
        let moved_addr = moved.local_addr().expect("moved");
        let moved_creds = creds("cccc", "c-password-0123456789");
        let our_agent = IceAgent::new(us.creds.clone(), moved_creds.clone(), true).expect("a");
        let their_agent = IceAgent::new(moved_creds, us.creds.clone(), false).expect("c");
        let responder = answer_checks(moved.clone(), their_agent);
        let restarted = far
            .restart_ice(Stream::Audio, our_agent, &[host(moved_addr)])
            .await;
        responder.abort();
        let _ = responder.await;
        assert_eq!(restarted.expect("ICE restarts"), moved_addr);
        let their_agent = IceAgent::new(
            creds("cccc", "c-password-0123456789"),
            us.creds.clone(),
            false,
        )
        .expect("c");
        assert_eq!(far.remote_addr(Stream::Audio).expect("audio"), moved_addr);
        far.rekey(Stream::Audio, &key(0x33)).expect("rekeys");

        let (moved_session, mut heard_by_moved) =
            far_end(moved, us.addr, their_agent, key(0x33), us.key.clone());
        hears_tone(&mut us.heard).await;
        hears_tone(&mut heard_by_moved).await;
        assert!(us.session.stats().packets_sent > sent_before);
        assert!(far.rekey(Stream::Video, &key(0x33)).is_err());
        moved_session.stop().await;
        us.session.stop().await;
    }

    #[tokio::test]
    async fn a_new_peer_key_alone_keeps_the_path() {
        let (mut us, them, _, theirs) = connected().await;
        let far = us.session.far_end();
        let path = far.remote_addr(Stream::Audio).expect("audio");
        them.stop().await;
        let agent = IceAgent::new(
            creds("bbbb", "b-password-0123456789"),
            us.creds.clone(),
            false,
        )
        .expect("b");
        far.rekey(Stream::Audio, &key(0x44)).expect("rekeys");
        let (rekeyed, mut heard_by_them) =
            far_end(theirs, us.addr, agent, key(0x44), us.key.clone());
        hears_tone(&mut us.heard).await;
        hears_tone(&mut heard_by_them).await;
        assert_eq!(far.remote_addr(Stream::Audio).expect("audio"), path);
        rekeyed.stop().await;
        us.session.stop().await;
    }

    #[tokio::test]
    async fn a_failed_ice_restart_leaves_the_call_where_it_was() {
        let (mut us, them, _, _) = connected().await;
        let far = us.session.far_end();
        let path = far.remote_addr(Stream::Audio).expect("audio");
        let silent = bind().await;
        let agent = IceAgent::new(
            us.creds.clone(),
            creds("dddd", "d-password-0123456789"),
            true,
        )
        .expect("a");
        let silent_addr = silent.local_addr().expect("silent");
        assert!(
            far.restart_ice(Stream::Audio, agent, &[host(silent_addr)])
                .await
                .is_err()
        );
        assert_eq!(far.remote_addr(Stream::Audio).expect("audio"), path);
        hears_tone(&mut us.heard).await;
        them.stop().await;
        us.session.stop().await;
    }

    /// Generous: debug builds on a slow CI runner sign and verify slowly,
    /// and a lost first flight waits a second for its retransmit.
    const HANDSHAKE_WAIT: Duration = Duration::from_secs(20);

    #[test]
    fn the_test_handshake_timeout_runs_out_before_the_tests_stop_waiting_for_keys() {
        assert!(
            crate::dtls::HANDSHAKE_TIMEOUT < HANDSHAKE_WAIT,
            "tests that wait out a stalled handshake must see it fail, not their own wait"
        );
    }

    fn identity() -> Arc<DtlsIdentity> {
        Arc::new(DtlsIdentity::generate().expect("certificate"))
    }

    fn dtls(ours: &Arc<DtlsIdentity>, theirs: &DtlsIdentity, role: DtlsRole) -> Keying {
        Keying::Dtls(DtlsParams {
            identity: ours.clone(),
            remote_fingerprint: theirs.fingerprint().clone(),
            role,
        })
    }

    struct DtlsEnd {
        session: MediaSession,
        heard: Receiver<Vec<i16>>,
    }

    /// One end of a call on `socket` sending to `remote` with a tone of
    /// `pitch`, keyed by `keying`.
    fn dtls_end(socket: Arc<UdpSocket>, remote: SocketAddr, keying: Keying, pitch: f64) -> DtlsEnd {
        let (sink, heard) = ChannelSink::new(256);
        let session = MediaSession::start(
            SessionConfig {
                socket,
                remote_addr: remote,
                keying,
                ice: None,
                video: None,
                ssrc: None,
            },
            Box::new(ToneSource::new(pitch)),
            Box::new(sink),
        )
        .expect("starts");
        DtlsEnd { session, heard }
    }

    async fn secured(end: &DtlsEnd) -> Result<()> {
        time::timeout(HANDSHAKE_WAIT, end.session.far_end().secured(Stream::Audio))
            .await
            .context("the handshake neither finished nor failed in time")?
    }

    async fn dtls_pair(
        (a_id, b_id): (&Arc<DtlsIdentity>, &Arc<DtlsIdentity>),
        a_role: DtlsRole,
    ) -> (DtlsEnd, DtlsEnd) {
        let b_role = match a_role {
            DtlsRole::Client => DtlsRole::Server,
            DtlsRole::Server => DtlsRole::Client,
        };
        let (sock_a, sock_b) = (bind().await, bind().await);
        let (addr_a, addr_b) = (
            sock_a.local_addr().expect("a"),
            sock_b.local_addr().expect("b"),
        );
        let b = dtls_end(sock_b, addr_a, dtls(b_id, a_id, b_role), 660.0);
        let a = dtls_end(sock_a, addr_b, dtls(a_id, b_id, a_role), 440.0);
        (a, b)
    }

    #[tokio::test]
    async fn audio_flows_both_ways_once_a_dtls_handshake_agrees_the_keys_in_either_role() {
        let (one, two) = (identity(), identity());
        for a_role in [DtlsRole::Client, DtlsRole::Server] {
            let (mut a, mut b) = dtls_pair((&one, &two), a_role).await;
            secured(&a).await.expect("a's handshake");
            secured(&b).await.expect("b's handshake");
            hears_tone(&mut a.heard).await;
            hears_tone(&mut b.heard).await;
            assert_eq!(
                a.session.far_end().security(Stream::Audio).expect("audio"),
                Security::Secured
            );
            assert!(
                a.session.far_end().rekey(Stream::Audio, &key(1)).is_err(),
                "DTLS keys aren't replaced from the SDP"
            );
            a.session.stop().await;
            b.session.stop().await;
        }
    }

    #[tokio::test]
    async fn a_certificate_that_does_not_match_the_fingerprint_fails_and_nothing_is_sent() {
        let (one, two, stranger) = (identity(), identity(), identity());
        let (sock_a, sock_b) = (bind().await, bind().await);
        let (addr_a, addr_b) = (
            sock_a.local_addr().expect("a"),
            sock_b.local_addr().expect("b"),
        );
        let mut b = dtls_end(sock_b, addr_a, dtls(&two, &one, DtlsRole::Server), 660.0);
        let a = dtls_end(
            sock_a,
            addr_b,
            dtls(&one, &stranger, DtlsRole::Client),
            440.0,
        );
        let error = secured(&a).await.expect_err("mismatch").to_string();
        assert!(error.contains("fingerprint"), "{error}");
        time::sleep(FRAME_INTERVAL * 10).await;
        let at_a = a.session.stop().await;
        assert_eq!(at_a.packets_sent, 0, "no media without agreed keys");
        assert_eq!(at_a.rtcp_sent, 0);
        assert!(b.heard.try_recv().is_err());
        assert_eq!(b.session.stop().await.packets_sent, 0);
    }

    #[tokio::test]
    async fn a_new_fingerprint_runs_a_new_handshake_while_the_call_goes_on() {
        let (one, two, renewed) = (identity(), identity(), identity());
        let (mut a, mut b) = dtls_pair((&one, &two), DtlsRole::Client).await;
        secured(&a).await.expect("a's handshake");
        secured(&b).await.expect("b's handshake");
        hears_tone(&mut a.heard).await;
        let Keying::Dtls(b_params) = dtls(&renewed, &one, DtlsRole::Server) else {
            unreachable!("dtls() makes DTLS keying");
        };
        b.session
            .far_end()
            .rehandshake(Stream::Audio, b_params)
            .expect("b starts over");
        let Keying::Dtls(a_params) = dtls(&one, &renewed, DtlsRole::Client) else {
            unreachable!("dtls() makes DTLS keying");
        };
        a.session
            .far_end()
            .rehandshake(Stream::Audio, a_params)
            .expect("a starts over");
        secured(&a).await.expect("a's second handshake");
        secured(&b).await.expect("b's second handshake");
        hears_tone(&mut a.heard).await;
        hears_tone(&mut b.heard).await;
        a.session.stop().await;
        b.session.stop().await;
    }

    fn dtls_params(ours: &Arc<DtlsIdentity>, theirs: &DtlsIdentity, role: DtlsRole) -> DtlsParams {
        DtlsParams {
            identity: ours.clone(),
            remote_fingerprint: theirs.fingerprint().clone(),
            role,
        }
    }

    #[tokio::test]
    async fn a_second_quick_rehandshake_that_fails_is_reported_and_drops_the_keys() {
        let (one, two, renewed, stranger) = (identity(), identity(), identity(), identity());
        let (mut a, b) = dtls_pair((&one, &two), DtlsRole::Client).await;
        secured(&a).await.expect("a's handshake");
        secured(&b).await.expect("b's handshake");
        hears_tone(&mut a.heard).await;
        let (far_a, far_b) = (a.session.far_end(), b.session.far_end());
        far_b
            .rehandshake(Stream::Audio, dtls_params(&renewed, &one, DtlsRole::Server))
            .expect("b starts over");
        far_a
            .rehandshake(Stream::Audio, dtls_params(&one, &renewed, DtlsRole::Client))
            .expect("a's first new handshake");
        far_a
            .rehandshake(
                Stream::Audio,
                dtls_params(&one, &stranger, DtlsRole::Client),
            )
            .expect("a's second new handshake");
        let error = secured(&a).await.expect_err("the newest handshake fails");
        assert!(error.to_string().contains("fingerprint"), "{error}");
        assert!(matches!(
            far_a.security(Stream::Audio).expect("audio"),
            Security::Failed(_)
        ));
        let sent = a.session.stats().packets_sent;
        time::sleep(FRAME_INTERVAL * 10).await;
        assert_eq!(
            a.session.stats().packets_sent,
            sent,
            "nothing goes out under keys a superseded handshake left"
        );
        a.session.stop().await;
        b.session.stop().await;
    }

    #[tokio::test]
    async fn one_forged_alert_mid_handshake_starts_the_association_over_instead_of_failing() {
        let (one, two) = (identity(), identity());
        let (sock_a, sock_b) = (bind().await, bind().await);
        let (addr_a, addr_b) = (
            sock_a.local_addr().expect("a"),
            sock_b.local_addr().expect("b"),
        );
        let mut a = dtls_end(sock_a, addr_b, dtls(&one, &two, DtlsRole::Client), 440.0);
        sock_b
            .send_to(&crate::dtls::FORGED_ALERT, addr_a)
            .await
            .expect("forged alert");
        let deadline = time::Instant::now() + HANDSHAKE_WAIT;
        while a.session.stats().dtls_retries == 0 && time::Instant::now() < deadline {
            time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            a.session.stats().dtls_retries,
            1,
            "the alert broke the first try"
        );
        let mut b = dtls_end(sock_b, addr_a, dtls(&two, &one, DtlsRole::Server), 660.0);
        secured(&a).await.expect("a's second try");
        secured(&b).await.expect("b's handshake");
        hears_tone(&mut a.heard).await;
        hears_tone(&mut b.heard).await;
        a.session.stop().await;
        b.session.stop().await;
    }

    /// Forwards between `a` and `b`, and once `target` has had `after`
    /// datagrams from the other side, sends it a forged alert from the
    /// relay's address, which is the one it talks to.
    async fn forging_relay(
        socket: Arc<UdpSocket>,
        (a, b): (SocketAddr, SocketAddr),
        target: SocketAddr,
        after: usize,
    ) {
        let mut buf = [0u8; RECV_BUFFER_LEN];
        let mut to_target = 0;
        loop {
            let Ok((len, from)) = socket.recv_from(&mut buf).await else {
                continue;
            };
            let to = if from == a { b } else { a };
            let _ = socket.send_to(&buf[..len], to).await;
            if to == target && classify(&buf[..len]) == Datagram::Dtls {
                to_target += 1;
                if to_target == after {
                    let _ = socket.send_to(&crate::dtls::FORGED_ALERT, target).await;
                }
            }
        }
    }

    /// A client and a server behind a relay that forges an alert to
    /// `target` once it has had `after` DTLS datagrams.
    async fn forged_mid_handshake(
        target_is_client: bool,
        after: usize,
    ) -> (DtlsEnd, DtlsEnd, JoinHandle<()>) {
        let (one, two) = (identity(), identity());
        let (sock_a, sock_b, relay) = (bind().await, bind().await, bind().await);
        let (addr_a, addr_b) = (
            sock_a.local_addr().expect("a"),
            sock_b.local_addr().expect("b"),
        );
        let relay_addr = relay.local_addr().expect("relay");
        let target = if target_is_client { addr_a } else { addr_b };
        let relay = tokio::spawn(forging_relay(relay, (addr_a, addr_b), target, after));
        let b = dtls_end(
            sock_b,
            relay_addr,
            dtls(&two, &one, DtlsRole::Server),
            660.0,
        );
        let a = dtls_end(
            sock_a,
            relay_addr,
            dtls(&one, &two, DtlsRole::Client),
            440.0,
        );
        (a, b, relay)
    }

    #[tokio::test]
    async fn a_forged_alert_after_the_cookie_reaches_the_client_and_the_call_recovers() {
        let (mut a, mut b, relay) = forged_mid_handshake(true, 1).await;
        secured(&a).await.expect("a's second try");
        secured(&b).await.expect("b met the new hello");
        hears_tone(&mut a.heard).await;
        hears_tone(&mut b.heard).await;
        assert_eq!(
            a.session.stats().dtls_retries,
            1,
            "the client started over once"
        );
        relay.abort();
        a.session.stop().await;
        b.session.stop().await;
    }

    #[tokio::test]
    async fn a_forged_alert_after_the_cookie_flight_reaches_the_server_and_both_ends_fail_in_time()
    {
        let started = time::Instant::now();
        let (a, b, relay) = forged_mid_handshake(false, 2).await;
        let (at_a, at_b) = tokio::join!(secured(&a), secured(&b));
        let took = started.elapsed();
        assert_eq!(
            b.session.stats().dtls_retries,
            1,
            "the alert broke the server's first try"
        );
        assert!(
            at_a.is_err() && at_b.is_err(),
            "a client already past its cookie flight doesn't start over, so the \
             restarted server never hears a ClientHello it can answer"
        );
        assert!(
            took <= crate::dtls::HANDSHAKE_TIMEOUT + Duration::from_secs(3),
            "both gave up after {took:?}"
        );
        assert!(matches!(
            b.session.far_end().security(Stream::Audio).expect("audio"),
            Security::Failed(_)
        ));
        relay.abort();
        a.session.stop().await;
        b.session.stop().await;
    }

    #[tokio::test]
    async fn a_server_renegotiation_no_client_starts_fails_after_the_handshake_timeout() {
        let (one, two, renewed) = (identity(), identity(), identity());
        let (a, b) = dtls_pair((&one, &two), DtlsRole::Client).await;
        secured(&a).await.expect("a's handshake");
        secured(&b).await.expect("b's handshake");
        let far_b = b.session.far_end();
        let started = time::Instant::now();
        far_b
            .rehandshake(Stream::Audio, dtls_params(&renewed, &one, DtlsRole::Server))
            .expect("b starts over");
        let reason = time::timeout(HANDSHAKE_WAIT, far_b.lost(Stream::Audio))
            .await
            .expect("b's keys are lost in time");
        assert!(reason.contains("longer than"), "{reason}");
        assert!(started.elapsed() >= crate::dtls::HANDSHAKE_TIMEOUT);
        a.session.stop().await;
        b.session.stop().await;
    }

    #[tokio::test]
    async fn a_stalled_renegotiation_keeps_audio_on_the_old_keys_only_until_its_timeout() {
        let (one, two, renewed) = (identity(), identity(), identity());
        let (mut a, b) = dtls_pair((&one, &two), DtlsRole::Client).await;
        secured(&a).await.expect("a's handshake");
        secured(&b).await.expect("b's handshake");
        let far_b = b.session.far_end();
        far_b
            .rehandshake(Stream::Audio, dtls_params(&renewed, &one, DtlsRole::Server))
            .expect("b starts over");
        time::sleep(crate::dtls::HANDSHAKE_TIMEOUT / 2).await;
        assert_eq!(
            far_b.security(Stream::Audio).expect("audio"),
            Security::Handshaking
        );
        hears_tone(&mut a.heard).await;
        time::timeout(HANDSHAKE_WAIT, far_b.lost(Stream::Audio))
            .await
            .expect("b's keys are lost in time");
        let sent = b.session.stats().packets_sent;
        time::sleep(FRAME_INTERVAL * 10).await;
        assert_eq!(
            b.session.stats().packets_sent,
            sent,
            "nothing goes out under the old keys once the new handshake gave up"
        );
        a.session.stop().await;
        b.session.stop().await;
    }

    /// Its own runtime, with fewer waiters than workers and a shutdown
    /// that doesn't wait on wedged threads, so a deadlock fails the bound
    /// instead of hanging the run.
    #[test]
    fn waiting_for_lost_keys_while_handshakes_start_stop_and_report_never_deadlocks() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("runtime");
        let finished = runtime.block_on(async {
            let (one, two) = (identity(), identity());
            let (sock, peer) = (bind().await, bind().await);
            let alone = dtls_end(
                sock,
                peer.local_addr().expect("peer"),
                dtls(&one, &two, DtlsRole::Client),
                440.0,
            );
            let far = alone.session.far_end();
            let waiters: Vec<_> = (0..2)
                .map(|_| {
                    let far = far.clone();
                    tokio::spawn(async move {
                        loop {
                            far.lost(Stream::Audio).await;
                            tokio::task::yield_now().await;
                        }
                    })
                })
                .collect();
            let hammers: Vec<_> = (0..4)
                .map(|_| {
                    let far = far.clone();
                    let params = dtls_params(&one, &two, DtlsRole::Server);
                    tokio::task::spawn_blocking(move || {
                        for _ in 0..2_000 {
                            far.rehandshake(Stream::Audio, params.clone()).ok();
                            far.drop_keys(Stream::Audio).ok();
                        }
                    })
                })
                .collect();
            let finished = time::timeout(Duration::from_secs(20), async {
                for hammer in hammers {
                    hammer.await.expect("hammer");
                }
            })
            .await;
            for waiter in waiters {
                waiter.abort();
            }
            finished.is_ok()
        });
        runtime.shutdown_timeout(Duration::from_secs(1));
        assert!(finished, "start, stop and report wedged against a waiter");
    }

    #[tokio::test]
    async fn dropping_a_streams_keys_stops_its_running_handshake() {
        let (one, two, renewed) = (identity(), identity(), identity());
        let (a, b) = dtls_pair((&one, &two), DtlsRole::Client).await;
        secured(&a).await.expect("a's handshake");
        secured(&b).await.expect("b's handshake");
        let (far_a, far_b) = (a.session.far_end(), b.session.far_end());
        far_b
            .rehandshake(Stream::Audio, dtls_params(&renewed, &one, DtlsRole::Server))
            .expect("b starts over");
        far_a
            .rehandshake(Stream::Audio, dtls_params(&one, &renewed, DtlsRole::Client))
            .expect("a starts over");
        far_a.drop_keys(Stream::Audio).expect("dropped");
        time::sleep(DTLS_RESTART_QUIET * 4).await;
        assert!(matches!(
            far_a.security(Stream::Audio).expect("audio"),
            Security::Failed(_)
        ));
        let sent = a.session.stats().packets_sent;
        time::sleep(FRAME_INTERVAL * 10).await;
        assert_eq!(a.session.stats().packets_sent, sent, "no keys came back");
        a.session.stop().await;
        b.session.stop().await;
    }

    const VIDEO_PT: u8 = 96;
    const TICKS_PER_FRAME: u32 = 3000;

    fn synthetic_nal(header: u8, len: usize, index: u32) -> Vec<u8> {
        std::iter::once(header)
            .chain((1..len).map(|j| ((index as usize * 7 + j) % 255 + 1) as u8))
            .collect()
    }

    struct ScriptedVideo {
        index: u32,
        keyframe_next: bool,
        sent: Arc<Mutex<Vec<AccessUnit>>>,
        keyframe_requests: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl VideoSource for ScriptedVideo {
        fn next_access_unit(&mut self) -> Option<VideoFrame> {
            let i = self.index;
            self.index += 1;
            let nals = if std::mem::replace(&mut self.keyframe_next, false) {
                vec![
                    synthetic_nal(0x67, 10, i),
                    synthetic_nal(0x68, 4, i),
                    synthetic_nal(0x65, 3000, i),
                ]
            } else {
                vec![synthetic_nal(0x41, 1500, i)]
            };
            let timestamp = i * TICKS_PER_FRAME;
            lock(&self.sent).push(AccessUnit {
                timestamp,
                nals: nals.clone(),
            });
            Some(VideoFrame {
                annex_b: video::to_annex_b(&nals),
                timestamp,
            })
        }

        fn request_keyframe(&mut self) {
            self.keyframe_requests.fetch_add(1, Ordering::Relaxed);
            self.keyframe_next = true;
        }
    }

    struct NoVideo;

    impl VideoSource for NoVideo {
        fn next_access_unit(&mut self) -> Option<VideoFrame> {
            None
        }
        fn request_keyframe(&mut self) {}
    }

    struct ChannelVideoSink(tokio::sync::mpsc::Sender<AccessUnit>);

    impl VideoSink for ChannelVideoSink {
        fn show(&mut self, unit: AccessUnit) {
            let _ = self.0.try_send(unit);
        }
    }

    struct VideoCall {
        a: MediaSession,
        b: MediaSession,
        heard_by_b: Receiver<Vec<i16>>,
        shown_at_b: Receiver<AccessUnit>,
        sent_by_a: Arc<Mutex<Vec<AccessUnit>>>,
        keyframe_requests_at_a: Arc<std::sync::atomic::AtomicUsize>,
    }

    fn video_config(
        local: u8,
        remote: u8,
        source: Box<dyn VideoSource>,
        sink: Box<dyn VideoSink>,
        transport: Option<VideoTransport>,
    ) -> VideoConfig {
        VideoConfig {
            payload_type: VIDEO_PT,
            wrapping: Wrapping::Plain,
            mtu: video::DEFAULT_MTU,
            keying: sdes(key(local), key(remote)),
            source,
            sink,
            transport,
            ssrc: None,
        }
    }

    /// A sends a tone and video to B. Both ends talk to `a_remote` and
    /// `b_remote`, so a relay can sit between them.
    fn start_video_call(
        sockets: (Arc<UdpSocket>, Arc<UdpSocket>),
        remotes: (SocketAddr, SocketAddr),
        video_transports: (Option<VideoTransport>, Option<VideoTransport>),
    ) -> VideoCall {
        let sent_by_a = Arc::new(Mutex::new(Vec::new()));
        let keyframe_requests_at_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source = ScriptedVideo {
            index: 0,
            keyframe_next: true,
            sent: sent_by_a.clone(),
            keyframe_requests: keyframe_requests_at_a.clone(),
        };
        let (shown_tx, shown_at_b) = tokio::sync::mpsc::channel(4096);
        let (null_tx, _) = tokio::sync::mpsc::channel(1);
        let a = MediaSession::start(
            SessionConfig {
                socket: sockets.0,
                remote_addr: remotes.0,
                keying: sdes(key(0x11), key(0x22)),
                ice: None,
                video: Some(video_config(
                    0x55,
                    0x66,
                    Box::new(source),
                    Box::new(ChannelVideoSink(null_tx)),
                    video_transports.0,
                )),
                ssrc: None,
            },
            Box::new(ToneSource::default()),
            Box::new(NullSink),
        )
        .expect("a starts");
        let (sink, heard_by_b) = ChannelSink::new(1024);
        let b = MediaSession::start(
            SessionConfig {
                socket: sockets.1,
                remote_addr: remotes.1,
                keying: sdes(key(0x22), key(0x11)),
                ice: None,
                video: Some(video_config(
                    0x66,
                    0x55,
                    Box::new(NoVideo),
                    Box::new(ChannelVideoSink(shown_tx)),
                    video_transports.1,
                )),
                ssrc: None,
            },
            Box::new(SilenceSource),
            Box::new(sink),
        )
        .expect("b starts");
        VideoCall {
            a,
            b,
            heard_by_b,
            shown_at_b,
            sent_by_a,
            keyframe_requests_at_a,
        }
    }

    /// Forwards between `a` and `b`, dropping the `drop_nth` video packet
    /// from `a`. Payload type and order are readable without the keys.
    async fn relay(socket: Arc<UdpSocket>, a: SocketAddr, b: SocketAddr, drop_nth: usize) {
        let mut buf = [0u8; RECV_BUFFER_LEN];
        let mut video_from_a = 0;
        loop {
            let Ok((len, from)) = socket.recv_from(&mut buf).await else {
                continue;
            };
            let data = &buf[..len];
            let to = if from == a { b } else { a };
            if from == a
                && classify(data) == Datagram::Rtp
                && data[1] & RTP_PAYLOAD_TYPE_MASK == VIDEO_PT
            {
                video_from_a += 1;
                if video_from_a == drop_nth {
                    continue;
                }
            }
            let _ = socket.send_to(data, to).await;
        }
    }

    async fn next_unit(rx: &mut Receiver<AccessUnit>) -> AccessUnit {
        time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("a video frame within 2 s")
            .expect("sink open")
    }

    fn assert_sent_intact(unit: &AccessUnit, sent: &Mutex<Vec<AccessUnit>>) {
        let index = (unit.timestamp / TICKS_PER_FRAME) as usize;
        assert_eq!(Some(unit), lock(sent).get(index), "frame {index} intact");
    }

    #[tokio::test]
    async fn video_runs_next_to_audio_and_loss_brings_a_keyframe() {
        const DROPPED_VIDEO_PACKET: usize = 20;
        let (sock_a, sock_b, relay_sock) = (bind().await, bind().await, bind().await);
        let addr_a = sock_a.local_addr().expect("a");
        let addr_b = sock_b.local_addr().expect("b");
        let relay_addr = relay_sock.local_addr().expect("relay");
        let relay = tokio::spawn(relay(relay_sock, addr_a, addr_b, DROPPED_VIDEO_PACKET));
        let mut call = start_video_call((sock_a, sock_b), (relay_addr, relay_addr), (None, None));

        let first = next_unit(&mut call.shown_at_b).await;
        assert_eq!(first.timestamp, 0);
        assert!(first.is_keyframe());
        assert_sent_intact(&first, &call.sent_by_a);

        let mut last = first.timestamp;
        let mut gap_seen = false;
        let mut keyframe_after_gap = false;
        let mut after_recovery = 0;
        while after_recovery < 5 {
            let unit = next_unit(&mut call.shown_at_b).await;
            assert!(unit.timestamp > last, "frames arrive in order");
            assert_sent_intact(&unit, &call.sent_by_a);
            gap_seen |= unit.timestamp != last + TICKS_PER_FRAME;
            if gap_seen && unit.is_keyframe() {
                keyframe_after_gap = true;
            }
            if keyframe_after_gap {
                after_recovery += 1;
            }
            assert!(
                !gap_seen || keyframe_after_gap,
                "the first frame after a gap is a keyframe"
            );
            last = unit.timestamp;
        }
        assert!(gap_seen && keyframe_after_gap);
        assert!(
            call.keyframe_requests_at_a.load(Ordering::Relaxed) >= 1,
            "the PLI reached the source"
        );
        assert!(rms(&next_frame(&mut call.heard_by_b).await) > 10_000.0);

        let at_a = call.a.stop().await;
        let at_b = call.b.stop().await;
        relay.abort();
        assert!(at_b.pli_sent >= 1);
        assert!(at_b.video_frames_dropped >= 1);
        assert!(at_a.keyframe_requests >= 1);
        assert_eq!(at_b.rejected, 0);
        assert!(at_b.packets_received > 0 && at_b.video_packets_received > 0);
    }

    #[tokio::test]
    async fn video_can_run_on_its_own_socket() {
        let (audio_a, audio_b) = (bind().await, bind().await);
        let (video_a, video_b) = (bind().await, bind().await);
        let remotes = (
            audio_b.local_addr().expect("b"),
            audio_a.local_addr().expect("a"),
        );
        let transport = |socket: &Arc<UdpSocket>, peer: &Arc<UdpSocket>| VideoTransport {
            socket: socket.clone(),
            remote_addr: peer.local_addr().expect("peer"),
            ice: None,
        };
        let transports = (
            Some(transport(&video_a, &video_b)),
            Some(transport(&video_b, &video_a)),
        );
        let mut call = start_video_call((audio_a, audio_b), remotes, transports);
        for index in 0..5 {
            let unit = next_unit(&mut call.shown_at_b).await;
            assert_eq!(unit.timestamp, index * TICKS_PER_FRAME);
            assert_sent_intact(&unit, &call.sent_by_a);
        }
        assert!(rms(&next_frame(&mut call.heard_by_b).await) > 10_000.0);
        call.a.stop().await;
        let at_b = call.b.stop().await;
        assert_eq!(at_b.rejected, 0);
        assert_eq!(at_b.pli_sent, 0);
    }

    #[test]
    fn video_shares_no_payload_type_with_audio() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let mut config = video_config(1, 2, Box::new(NoVideo), Box::new(NullVideo), None);
            config.payload_type = rtp::PT_PCMU;
            let started = MediaSession::start(
                SessionConfig {
                    socket: bind().await,
                    remote_addr: "127.0.0.1:9".parse().expect("addr"),
                    keying: sdes(key(1), key(2)),
                    ice: None,
                    video: Some(config),
                    ssrc: None,
                },
                Box::new(SilenceSource),
                Box::new(NullSink),
            );
            assert!(started.is_err());
        });
    }

    struct NullVideo;

    impl VideoSink for NullVideo {
        fn show(&mut self, _unit: AccessUnit) {}
    }

    /// One end whose video shares the audio socket, both keyed by one DTLS
    /// handshake, sending scripted video.
    fn bundled_dtls_end(
        socket: Arc<UdpSocket>,
        remote: SocketAddr,
        (ours, theirs): (&Arc<DtlsIdentity>, &DtlsIdentity),
        role: DtlsRole,
    ) -> MediaSession {
        let source = ScriptedVideo {
            index: 0,
            keyframe_next: true,
            sent: Arc::new(Mutex::new(Vec::new())),
            keyframe_requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        MediaSession::start(
            SessionConfig {
                socket,
                remote_addr: remote,
                keying: dtls(ours, theirs, role),
                ice: None,
                video: Some(VideoConfig {
                    keying: dtls(ours, theirs, role),
                    ..video_config(0, 0, Box::new(source), Box::new(NullVideo), None)
                }),
                ssrc: None,
            },
            Box::new(ToneSource::default()),
            Box::new(NullSink),
        )
        .expect("starts")
    }

    async fn settles(far: &FarEnd) {
        time::timeout(HANDSHAKE_WAIT, far.secured(Stream::Audio))
            .await
            .expect("settles in time")
            .expect("secured");
    }

    #[tokio::test]
    async fn video_given_up_on_the_audio_socket_stays_dark_when_audio_rekeys() {
        let (one, two, renewed) = (identity(), identity(), identity());
        let (sock_a, sock_b) = (bind().await, bind().await);
        let (addr_a, addr_b) = (
            sock_a.local_addr().expect("a"),
            sock_b.local_addr().expect("b"),
        );
        let b = bundled_dtls_end(sock_b, addr_a, (&two, &one), DtlsRole::Server);
        let a = bundled_dtls_end(sock_a, addr_b, (&one, &two), DtlsRole::Client);
        let (far_a, far_b) = (a.far_end(), b.far_end());
        settles(&far_a).await;
        settles(&far_b).await;
        time::sleep(FRAME_INTERVAL * 5).await;
        assert!(a.stats().video_packets_sent > 0, "video ran before");
        far_a.drop_keys(Stream::Video).expect("video given up");
        far_b
            .rehandshake(Stream::Audio, dtls_params(&renewed, &one, DtlsRole::Server))
            .expect("b starts over");
        far_a
            .rehandshake(Stream::Audio, dtls_params(&one, &renewed, DtlsRole::Client))
            .expect("a starts over");
        settles(&far_a).await;
        settles(&far_b).await;
        let (audio, video) = (a.stats().packets_sent, a.stats().video_packets_sent);
        time::sleep(FRAME_INTERVAL * 10).await;
        assert!(
            a.stats().packets_sent > audio,
            "audio goes on under its new keys"
        );
        assert_eq!(
            a.stats().video_packets_sent,
            video,
            "audio's new keys don't bring video back"
        );
        a.stop().await;
        b.stop().await;
    }

    #[test]
    fn classifies_by_first_byte() {
        assert_eq!(classify(&[0x00, 0x01, 0, 0]), Datagram::Stun);
        assert_eq!(classify(&[0x80, 0x00, 0, 0]), Datagram::Rtp);
        assert_eq!(classify(&[0x80, 0x80, 0, 0]), Datagram::Rtp);
        assert_eq!(classify(&[0x80, 200, 0, 6]), Datagram::Rtcp);
        assert_eq!(classify(&[0x81, 201, 0, 6]), Datagram::Rtcp);
        assert_eq!(classify(&[0x16, 0xfe, 0xfd]), Datagram::Dtls);
        assert_eq!(classify(&[0x40, 0, 0]), Datagram::Other);
        assert_eq!(classify(&[]), Datagram::Other);
    }

    #[test]
    fn short_frames_are_padded_with_silence() {
        let payload = encode_frame(Some(vec![0; 10]));
        assert_eq!(payload.len(), rtp::SAMPLES_PER_PACKET);
        assert_eq!(encode_frame(None), rtp::silence_payload());
    }
}
