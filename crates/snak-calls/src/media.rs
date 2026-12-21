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

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tokio::time::{self, MissedTickBehavior};

use crate::ice::IceAgent;
use crate::rtcp::{self, RtpRecvStats, RtpSendStats};
use crate::rtp;
use crate::srtp::{self, SrtpContext, SrtpKeyingMaterial};
use crate::video::{self, AccessUnit, Depacketizer, Packetizer, Wrapping};

const FRAME_INTERVAL: Duration = Duration::from_millis(rtp::PACKET_INTERVAL_MS);
const RTCP_INTERVAL: Duration = Duration::from_secs(5);
const RECV_BUFFER_LEN: usize = 2048;
const RTCP_CNAME: &str = "snak";
pub(crate) const SAMPLE_RATE_HZ: f64 = 8000.0;
const VIDEO_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MIN_PLI_INTERVAL: Duration = Duration::from_millis(250);
const RTP_PAYLOAD_TYPE_MASK: u8 = 0x7F;

/// Gives the send loop one 20 ms frame (160 samples at 8 kHz) per tick.
/// `None` sends silence for that tick. Called on the runtime, so it must
/// not block.
pub trait AudioSource: Send + 'static {
    fn next_frame(&mut self) -> Option<Vec<i16>>;
}

/// Receives each decoded 20 ms frame. Called on the runtime, so it must
/// not block; drop frames rather than wait.
pub trait AudioSink: Send + 'static {
    fn play(&mut self, frame: Vec<i16>);
}

/// Sends nothing but silence.
#[derive(Debug, Default)]
pub struct SilenceSource;

impl AudioSource for SilenceSource {
    fn next_frame(&mut self) -> Option<Vec<i16>> {
        None
    }
}

/// A sine tone, for checking a call without a microphone.
#[derive(Debug, Clone)]
pub struct ToneSource {
    phase: f64,
    step: f64,
    amplitude: f64,
}

impl ToneSource {
    pub const DEFAULT_FREQUENCY_HZ: f64 = 1000.0;
    const AMPLITUDE: f64 = 0.8 * i16::MAX as f64;

    pub fn new(frequency_hz: f64) -> Self {
        Self {
            phase: 0.0,
            step: std::f64::consts::TAU * frequency_hz / SAMPLE_RATE_HZ,
            amplitude: Self::AMPLITUDE,
        }
    }
}

impl Default for ToneSource {
    fn default() -> Self {
        Self::new(Self::DEFAULT_FREQUENCY_HZ)
    }
}

impl AudioSource for ToneSource {
    fn next_frame(&mut self) -> Option<Vec<i16>> {
        let frame = (0..rtp::SAMPLES_PER_PACKET)
            .map(|_| {
                let sample = (self.phase.sin() * self.amplitude) as i16;
                self.phase = (self.phase + self.step) % std::f64::consts::TAU;
                sample
            })
            .collect();
        Some(frame)
    }
}

/// Hands frames to a channel; frames are dropped when the reader falls
/// behind.
#[derive(Debug)]
pub struct ChannelSink {
    tx: tokio::sync::mpsc::Sender<Vec<i16>>,
}

impl ChannelSink {
    pub fn new(capacity: usize) -> (Self, tokio::sync::mpsc::Receiver<Vec<i16>>) {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity);
        (Self { tx }, rx)
    }
}

impl AudioSink for ChannelSink {
    fn play(&mut self, frame: Vec<i16>) {
        let _ = self.tx.try_send(frame);
    }
}

/// Discards what it hears.
#[derive(Debug, Default)]
pub struct NullSink;

impl AudioSink for NullSink {
    fn play(&mut self, _frame: Vec<i16>) {}
}

/// One encoded frame for the video send loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// NAL units behind 3- or 4-byte start codes (Annex B).
    pub annex_b: Vec<u8>,
    /// 90 kHz RTP timestamp; [`video::VideoClock`] gives one.
    pub timestamp: u32,
}

/// Gives the send loop encoded frames. Polled every 10 ms; `None` means no
/// frame is ready yet. Called on the runtime, so it must not block.
pub trait VideoSource: Send + 'static {
    fn next_access_unit(&mut self) -> Option<VideoFrame>;
    /// The peer lost data or can't decode: make the next frame a keyframe.
    fn request_keyframe(&mut self);
}

/// Receives each complete access unit a decoder can start from or continue
/// with. Called on the runtime, so it must not block; drop frames rather
/// than wait.
pub trait VideoSink: Send + 'static {
    fn show(&mut self, unit: AccessUnit);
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
    /// Our SDES key from the video m-line.
    pub local_key: SrtpKeyingMaterial,
    /// The peer's SDES key from its video m-line.
    pub remote_key: SrtpKeyingMaterial,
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
}

/// What a session needs once ICE has picked a path.
pub struct SessionConfig {
    /// The socket ICE ran on; the session keeps using it.
    pub socket: Arc<UdpSocket>,
    pub remote_addr: SocketAddr,
    /// Our SDES key, the one in our SDP.
    pub local_key: SrtpKeyingMaterial,
    /// The peer's SDES key, from its SDP.
    pub remote_key: SrtpKeyingMaterial,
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

struct Shared {
    srtp: Mutex<SrtpContext>,
    stats: Mutex<MediaStats>,
    send: Mutex<RtpSendStats>,
    recv: Mutex<RecvState>,
    muted: AtomicBool,
}

struct VideoShared {
    srtp: Mutex<SrtpContext>,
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
    async fn receive(
        &mut self,
        socket: &UdpSocket,
        remote: SocketAddr,
        shared: &Shared,
        data: &[u8],
    ) {
        let plain = srtp::unprotect(&mut lock(&self.shared.srtp), data);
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
            self.send_pli(socket, remote, shared).await;
        }
    }

    async fn send_pli(&mut self, socket: &UdpSocket, remote: SocketAddr, shared: &Shared) {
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
        let protected = srtp::protect_rtcp(&mut lock(&self.shared.srtp), &pli);
        if let Ok(protected) = protected
            && socket.send_to(&protected, remote).await.is_ok()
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

/// A running audio stream. Dropping it stops the stream.
pub struct MediaSession {
    shared: Arc<Shared>,
    local_addr: SocketAddr,
    tasks: Vec<JoinHandle<()>>,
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
        let shared = Arc::new(Shared {
            srtp: Mutex::new(srtp::create_context(&config.local_key, &config.remote_key)),
            stats: Mutex::new(MediaStats::default()),
            send: Mutex::new(RtpSendStats {
                ssrc,
                ..RtpSendStats::default()
            }),
            recv: Mutex::new(RecvState::default()),
            muted: AtomicBool::new(false),
        });
        let mut tasks = vec![
            tokio::spawn(send_loop(
                config.socket.clone(),
                config.remote_addr,
                shared.clone(),
                ssrc,
                source,
            )),
            tokio::spawn(rtcp_loop(
                config.socket.clone(),
                config.remote_addr,
                shared.clone(),
            )),
        ];
        let mut video_on_audio_socket = None;
        if let Some(video) = config.video {
            if video.payload_type == rtp::PT_PCMU {
                anyhow::bail!("video can't use the audio payload type");
            }
            let packetizer = Packetizer::new(
                video.ssrc.map_or_else(random_ssrc, Ok)?,
                video.payload_type,
                video.mtu,
                video.wrapping,
            )?;
            let video_shared = Arc::new(VideoShared {
                srtp: Mutex::new(srtp::create_context(&video.local_key, &video.remote_key)),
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
            let (socket, remote) = match video.transport {
                Some(transport) => {
                    tasks.push(tokio::spawn(recv_loop(
                        transport.socket.clone(),
                        transport.remote_addr,
                        shared.clone(),
                        transport.ice,
                        None,
                        Some(rx),
                    )));
                    (transport.socket, transport.remote_addr)
                }
                None => {
                    video_on_audio_socket = Some(rx);
                    (config.socket.clone(), config.remote_addr)
                }
            };
            tasks.push(tokio::spawn(video_send_loop(
                socket,
                remote,
                shared.clone(),
                video_shared,
                packetizer,
                video.source,
            )));
        }
        tasks.push(tokio::spawn(recv_loop(
            config.socket,
            config.remote_addr,
            shared.clone(),
            config.ice,
            Some(sink),
            video_on_audio_socket,
        )));
        Ok(Self {
            shared,
            local_addr,
            tasks,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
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
    Rtp,
    Rtcp,
    Other,
}

/// RFC 7983 first-byte ranges, then RFC 5761 to tell RTCP from RTP.
fn classify(data: &[u8]) -> Datagram {
    match data {
        [0..=3, ..] => Datagram::Stun,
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
    socket: Arc<UdpSocket>,
    remote: SocketAddr,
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
        let protected = srtp::protect(&mut lock(&shared.srtp), &packet);
        if let Ok(protected) = protected
            && socket.send_to(&protected, remote).await.is_ok()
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
    socket: Arc<UdpSocket>,
    remote: SocketAddr,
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
            let protected = srtp::protect(&mut lock(&video.srtp), &packet);
            if let Ok(protected) = protected
                && socket.send_to(&protected, remote).await.is_ok()
            {
                lock(&shared.stats).video_packets_sent += 1;
            }
        }
    }
}

async fn rtcp_loop(socket: Arc<UdpSocket>, remote: SocketAddr, shared: Arc<Shared>) {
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
        let protected = srtp::protect_rtcp(&mut lock(&shared.srtp), &report);
        if let Ok(protected) = protected
            && socket.send_to(&protected, remote).await.is_ok()
        {
            lock(&shared.stats).rtcp_sent += 1;
        }
    }
}

async fn recv_loop(
    socket: Arc<UdpSocket>,
    remote: SocketAddr,
    shared: Arc<Shared>,
    ice: Option<IceAgent>,
    mut audio: Option<Box<dyn AudioSink>>,
    mut video: Option<VideoRx>,
) {
    let mut buf = [0u8; RECV_BUFFER_LEN];
    loop {
        let Ok((len, from)) = socket.recv_from(&mut buf).await else {
            time::sleep(FRAME_INTERVAL).await;
            continue;
        };
        let data = &buf[..len];
        match classify(data) {
            Datagram::Stun => {
                let answered = match &ice {
                    Some(agent) => agent.handle_stun_request(&socket, data, from).await,
                    None => None,
                };
                let mut stats = lock(&shared.stats);
                if answered.is_some() {
                    stats.stun_answered += 1;
                } else {
                    stats.ignored += 1;
                }
            }
            Datagram::Rtp if from == remote => {
                let payload_type = data[1] & RTP_PAYLOAD_TYPE_MASK;
                match (&mut video, &mut audio) {
                    (Some(video), _) if video.shared.payload_type == payload_type => {
                        video.receive(&socket, remote, &shared, data).await;
                    }
                    (_, Some(sink)) => receive_audio(&shared, sink.as_mut(), data),
                    _ => lock(&shared.stats).ignored += 1,
                }
            }
            Datagram::Rtcp if from == remote => {
                let report = audio
                    .as_ref()
                    .and_then(|_| srtp::unprotect_rtcp(&mut lock(&shared.srtp), data).ok())
                    .or_else(|| {
                        let video = video.as_ref()?;
                        srtp::unprotect_rtcp(&mut lock(&video.shared.srtp), data).ok()
                    });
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

fn receive_audio(shared: &Shared, sink: &mut dyn AudioSink, data: &[u8]) {
    let plain = srtp::unprotect(&mut lock(&shared.srtp), data);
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
    use crate::ice::{CandidateType, IceCandidate, IceCredentials, Transport};
    use tokio::sync::mpsc::Receiver;

    fn key(fill: u8) -> SrtpKeyingMaterial {
        SrtpKeyingMaterial {
            master_key: [fill; 16],
            master_salt: [fill.wrapping_add(1); 14],
            tag: 1,
        }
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
                local_key: key(0x11),
                remote_key: key(0x22),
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
                local_key: key_a.clone(),
                remote_key: key_b.clone(),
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
                local_key: key_b,
                remote_key: key_a,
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
                local_key: key_b.clone(),
                remote_key: key_peer.clone(),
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
            local_key: key(local),
            remote_key: key(remote),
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
                local_key: key(0x11),
                remote_key: key(0x22),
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
                local_key: key(0x22),
                remote_key: key(0x11),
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
                    local_key: key(1),
                    remote_key: key(2),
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

    #[test]
    fn classifies_by_first_byte() {
        assert_eq!(classify(&[0x00, 0x01, 0, 0]), Datagram::Stun);
        assert_eq!(classify(&[0x80, 0x00, 0, 0]), Datagram::Rtp);
        assert_eq!(classify(&[0x80, 0x80, 0, 0]), Datagram::Rtp);
        assert_eq!(classify(&[0x80, 200, 0, 6]), Datagram::Rtcp);
        assert_eq!(classify(&[0x81, 201, 0, 6]), Datagram::Rtcp);
        assert_eq!(classify(&[0x16, 0xfe, 0xfd]), Datagram::Other);
        assert_eq!(classify(&[]), Datagram::Other);
    }

    #[test]
    fn short_frames_are_padded_with_silence() {
        let payload = encode_frame(Some(vec![0; 10]));
        assert_eq!(payload.len(), rtp::SAMPLES_PER_PACKET);
        assert_eq!(encode_frame(None), rtp::silence_payload());
    }
}
