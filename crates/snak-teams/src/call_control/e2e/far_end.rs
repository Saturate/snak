// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The other person in a call: a real [`MediaSession`] on loopback that
//! offers or answers in SDP, runs ICE as the peer, sends a tone and, with
//! video, a synthetic camera, and keeps what it hears and sees. It keys
//! media with SDES, or with DTLS only, as Teams does.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use snak_calls::camera::{CameraSource, FrameGrabber, Grab};
use snak_calls::decode::{DecodingSink, LatestPicture};
use snak_calls::dtls::{DtlsIdentity, DtlsParams, DtlsRole, Setup};
use snak_calls::encode::{EncoderSettings, PixelFormat, RawFrame};
use snak_calls::ice::{self, IceAgent, IceCredentials};
use snak_calls::media::{
    AudioSink, AudioSource, Keying, MediaSession, SessionConfig, ToneSource, VideoConfig,
    VideoTransport,
};
use snak_calls::sdp;
use snak_calls::srtp;
use snak_calls::video::{self, VideoClock};
use tokio::net::UdpSocket;

use super::super::{FarSdp, RemoteKeys, RemoteMedia, RemoteVideo};
use crate::call_audio::{LiveSink, LiveSource};

/// What the far end says; Snak's side of a test call says [`NEAR_TONE_HZ`].
pub(crate) const FAR_TONE_HZ: f64 = 1_000.0;
pub(crate) const NEAR_TONE_HZ: f64 = 400.0;
/// A frame louder than this is someone talking, not silence.
const LOUD: i16 = 1_000;

pub(crate) const TEST_CAMERA: EncoderSettings = EncoderSettings {
    width: 64,
    height: 36,
    frame_rate: 30,
    bitrate_bps: 100_000,
    keyframe_interval: 30,
};

/// Every audio frame something heard, in order.
#[derive(Clone, Default)]
pub(crate) struct Heard(Arc<Mutex<Vec<Vec<i16>>>>);

impl Heard {
    fn push(&self, frame: Vec<i16>) {
        self.0.lock().expect("heard frames").push(frame);
    }

    pub(crate) fn len(&self) -> usize {
        self.0.lock().expect("heard frames").len()
    }

    pub(crate) fn since(&self, from: usize) -> Vec<Vec<i16>> {
        self.0
            .lock()
            .expect("heard frames")
            .get(from..)
            .unwrap_or_default()
            .to_vec()
    }

    /// Loud frames heard since frame `from`.
    pub(crate) fn loud_since(&self, from: usize) -> usize {
        self.since(from).iter().filter(|f| is_loud(f)).count()
    }

    /// The last `n` frames were all silence.
    pub(crate) fn quiet_for(&self, n: usize) -> bool {
        let frames = self.since(0);
        frames.len() >= n && frames.iter().rev().take(n).all(|f| !is_loud(f))
    }

    /// The pitch of the loud frames heard since `from`, from how often the
    /// signal crosses zero.
    pub(crate) fn pitch_since(&self, from: usize) -> f64 {
        let loud: Vec<i16> = self
            .since(from)
            .into_iter()
            .filter(|f| is_loud(f))
            .flatten()
            .collect();
        let crossings = loud.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
        let seconds = loud.len() as f64 / snak_calls::media::SAMPLE_RATE_HZ;
        crossings as f64 / 2.0 / seconds.max(f64::EPSILON)
    }
}

fn is_loud(frame: &[i16]) -> bool {
    frame.iter().any(|s| s.saturating_abs() > LOUD)
}

/// A speaker that keeps what it plays.
pub(crate) struct Ear(pub(crate) Heard);

impl AudioSink for Ear {
    fn play(&mut self, frame: Vec<i16>) {
        self.0.push(frame);
    }
}

impl LiveSink for Ear {
    fn is_lost(&self) -> bool {
        false
    }
}

/// A microphone that hears a steady tone.
pub(crate) struct Hum(pub(crate) ToneSource);

impl AudioSource for Hum {
    fn next_frame(&mut self) -> Option<Vec<i16>> {
        self.0.next_frame()
    }
}

impl LiveSource for Hum {
    fn is_lost(&self) -> bool {
        false
    }
}

/// A camera that films a gradient sliding by at about 30 pictures a second.
pub(crate) struct Gradient {
    frame: u8,
}

impl FrameGrabber for Gradient {
    fn grab(&mut self) -> Grab {
        std::thread::sleep(Duration::from_millis(33));
        self.frame = self.frame.wrapping_add(4);
        let (width, height) = (TEST_CAMERA.width, TEST_CAMERA.height);
        let pixels = (0..width * height)
            .map(|i| {
                u8::try_from(i % width)
                    .unwrap_or(0)
                    .wrapping_mul(3)
                    .wrapping_add(self.frame)
            })
            .collect();
        Ok(RawFrame::tight(width, height, PixelFormat::Gray, pixels))
    }
}

pub(crate) fn synthetic_camera(
    clock: Arc<VideoClock>,
    preview: Option<LatestPicture>,
) -> Result<CameraSource, String> {
    CameraSource::start(|| Ok(Gradient { frame: 0 }), TEST_CAMERA, clock, preview)
        .map_err(|e| e.to_string())
}

/// One media transport: a socket with its own ICE credentials and key.
struct Transport {
    socket: Arc<UdpSocket>,
    port: u16,
    ice: IceCredentials,
    candidates: Vec<ice::IceCandidate>,
    crypto: Option<String>,
}

impl Transport {
    async fn bind() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind on loopback");
        let addr = socket.local_addr().expect("socket address");
        Self {
            socket: Arc::new(socket),
            port: addr.port(),
            ice: IceCredentials {
                ufrag: sdp::generate_ice_ufrag(),
                pwd: sdp::generate_ice_pwd(),
            },
            candidates: ice::gather_host_candidates(addr),
            crypto: None,
        }
    }

    fn key(&self) -> srtp::SrtpKeyingMaterial {
        let line = self.crypto.as_deref().expect("offer or answer first");
        srtp::parse_crypto_line(line).expect("our own key parses")
    }
}

/// How the far end keys its media.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keys {
    /// `a=crypto` lines, as ost's peers did.
    Sdes,
    /// A fingerprint and `a=setup` on every m-line and no SDES key, as
    /// Teams offers and answers; its offers say `passive`.
    DtlsOnly,
}

/// The `a=setup` Teams' offers carry.
const TEAMS_OFFER_SETUP: Setup = Setup::Passive;

pub(crate) struct FarEnd {
    audio: Transport,
    video: Option<Transport>,
    keys: Keys,
    identity: Arc<DtlsIdentity>,
    /// The DTLS role a DTLS-only far end takes when it answers an offer
    /// that leaves the role open; `None` takes the client role.
    answer_role: Option<DtlsRole>,
    /// The last SDP exchange started from our offer, so Snak's SDP is an
    /// answer.
    offered: bool,
}

impl FarEnd {
    pub(crate) async fn new(video: bool) -> Self {
        Self::keyed(video, Keys::Sdes).await
    }

    pub(crate) async fn keyed(video: bool, keys: Keys) -> Self {
        let audio = Transport::bind().await;
        let video = if video {
            Some(Transport::bind().await)
        } else {
            None
        };
        Self {
            audio,
            video,
            keys,
            identity: Arc::new(DtlsIdentity::generate().expect("a DTLS certificate")),
            answer_role: None,
            offered: false,
        }
    }

    /// Answers offers that leave the DTLS role open as `role`: the server
    /// (`a=setup:passive`) is how Teams answers a placed call.
    pub(crate) fn answering_as(mut self, role: DtlsRole) -> Self {
        self.answer_role = Some(role);
        self
    }

    /// The far end's certificate, whose fingerprint its SDP carries.
    pub(crate) fn identity(&self) -> &Arc<DtlsIdentity> {
        &self.identity
    }

    /// The far end's offer, as a caller's client sends it.
    pub(crate) fn offer(&mut self) -> String {
        self.offered = true;
        let dtls = (self.keys == Keys::DtlsOnly).then(|| sdp::OfferDtls {
            fingerprint: self.identity.fingerprint(),
            setup: TEAMS_OFFER_SETUP,
        });
        let offer = match &mut self.video {
            None => {
                let offer = sdp::generate_sdp_offer(
                    "127.0.0.1",
                    self.audio.port,
                    &self.audio.ice.ufrag,
                    &self.audio.ice.pwd,
                    &self.audio.candidates,
                    dtls,
                );
                self.audio.crypto = Some(offer.crypto_line);
                offer.sdp
            }
            Some(video) => {
                let offer = sdp::generate_av_sdp_offer(&sdp::AvSdpParams {
                    local_ip: "127.0.0.1",
                    audio_port: self.audio.port,
                    video_port: video.port,
                    audio_ufrag: &self.audio.ice.ufrag,
                    audio_pwd: &self.audio.ice.pwd,
                    video_ufrag: &video.ice.ufrag,
                    video_pwd: &video.ice.pwd,
                    audio_candidates: &self.audio.candidates,
                    video_candidates: &video.candidates,
                    video_ssrc_base: 7_000,
                    audio_ssrc: 6_000,
                    dtls,
                });
                self.audio.crypto = Some(offer.audio_crypto_line);
                video.crypto = Some(offer.video_crypto_line);
                offer.sdp
            }
        };
        match self.keys {
            Keys::Sdes => offer,
            Keys::DtlsOnly => without_sdes(&offer),
        }
    }

    /// The far end's answer to Snak's `offer`.
    pub(crate) fn answer(&mut self, offer: &str) -> String {
        self.offered = false;
        let audio_crypto = sdp::generate_crypto_line();
        let video_crypto = self.video.as_ref().map(|_| sdp::generate_crypto_line());
        let (sdes, dtls) = match self.keys {
            Keys::Sdes => (true, None),
            Keys::DtlsOnly => (
                false,
                Some(sdp::LocalDtls {
                    fingerprint: self.identity.fingerprint(),
                    role: self.answer_role,
                }),
            ),
        };
        let answer = sdp::generate_sdp_answer_to(
            offer,
            &sdp::AnswerParams {
                local_ip: "127.0.0.1",
                audio: sdp::LocalMedia {
                    port: self.audio.port,
                    ufrag: &self.audio.ice.ufrag,
                    pwd: &self.audio.ice.pwd,
                    crypto_line: sdes.then_some(audio_crypto.as_str()),
                    dtls,
                    candidates: &self.audio.candidates,
                    ssrc: None,
                },
                video: self
                    .video
                    .as_ref()
                    .zip(video_crypto.as_deref())
                    .map(|(v, crypto)| sdp::LocalMedia {
                        port: v.port,
                        ufrag: &v.ice.ufrag,
                        pwd: &v.ice.pwd,
                        crypto_line: sdes.then_some(crypto),
                        dtls,
                        candidates: &v.candidates,
                        ssrc: None,
                    }),
            },
        )
        .expect("Snak's offer can be answered");
        self.audio.crypto = Some(audio_crypto);
        if let Some(video) = &mut self.video {
            video.crypto = video_crypto;
        }
        answer
    }

    /// Which side of the exchange Snak's SDP is.
    fn snaks_side(&self) -> FarSdp {
        if self.offered {
            FarSdp::Answer
        } else {
            FarSdp::Offer {
                current: self.answer_role,
            }
        }
    }

    fn keying(&self, transport: &Transport, keys: &RemoteKeys) -> Keying {
        match keys {
            RemoteKeys::Sdes(remote) => Keying::Sdes {
                local: transport.key(),
                remote: remote.clone(),
            },
            RemoteKeys::Dtls { fingerprint, role } => Keying::Dtls(DtlsParams {
                identity: self.identity.clone(),
                remote_fingerprint: fingerprint.clone(),
                role: *role,
            }),
        }
    }

    /// Runs ICE against Snak's `remote_sdp` and starts media. A DTLS-only
    /// far end reads past Snak's SDES keys, as its answer did.
    pub(crate) async fn connect(&self, remote_sdp: &str, controlling: bool) -> FarCall {
        let remote_sdp = &match self.keys {
            Keys::Sdes => remote_sdp.to_string(),
            Keys::DtlsOnly => without_sdes(remote_sdp),
        };
        let remote = RemoteMedia::from_sdp(remote_sdp, self.snaks_side(), None)
            .expect("Snak's SDP has usable audio");
        let agent = IceAgent::new(self.audio.ice.clone(), remote.ice.clone(), controlling)
            .expect("ICE agent");
        let picture = LatestPicture::default();
        let (path, video) = tokio::join!(
            agent.check_connectivity(&self.audio.socket, &remote.candidates),
            self.connect_video(remote_sdp, controlling, picture.clone()),
        );
        let path = path.expect("audio ICE connects on loopback");
        let ice = IceAgent::new(self.audio.ice.clone(), remote.ice, agent.is_controlling())
            .expect("ICE agent");
        let heard = Heard::default();
        let media = MediaSession::start(
            SessionConfig {
                socket: self.audio.socket.clone(),
                remote_addr: path.remote_addr,
                keying: self.keying(&self.audio, &remote.keys),
                ice: Some(ice),
                video,
                ssrc: None,
            },
            Box::new(ToneSource::new(FAR_TONE_HZ)),
            Box::new(Ear(heard.clone())),
        )
        .expect("far end media starts");
        FarCall {
            media,
            heard,
            picture,
        }
    }

    async fn connect_video(
        &self,
        remote_sdp: &str,
        controlling: bool,
        picture: LatestPicture,
    ) -> Option<VideoConfig> {
        let local = self.video.as_ref()?;
        let remote = RemoteVideo::from_sdp(remote_sdp, self.snaks_side(), None)?;
        let agent =
            IceAgent::new(local.ice.clone(), remote.ice.clone(), controlling).expect("ICE agent");
        let path = agent
            .check_connectivity(&local.socket, &remote.candidates)
            .await
            .expect("video ICE connects on loopback");
        let ice = IceAgent::new(
            local.ice.clone(),
            remote.ice.clone(),
            agent.is_controlling(),
        )
        .expect("ICE agent");
        let clock = Arc::new(VideoClock::new().expect("video clock"));
        let (camera, decoder) = tokio::task::spawn_blocking(move || {
            (
                synthetic_camera(clock, None).expect("synthetic camera"),
                DecodingSink::start(picture).expect("decoder"),
            )
        })
        .await
        .expect("camera and decoder start");
        Some(VideoConfig {
            payload_type: remote.format.payload_type,
            wrapping: remote.wrapping(),
            mtu: video::DEFAULT_MTU,
            keying: self.keying(local, &remote.keys),
            source: Box::new(camera),
            sink: Box::new(decoder),
            transport: Some(VideoTransport {
                socket: local.socket.clone(),
                remote_addr: path.remote_addr,
                ice: Some(ice),
            }),
            ssrc: None,
        })
    }
}

/// `sdp` without its SDES keys.
pub(crate) fn without_sdes(sdp: &str) -> String {
    let mut out: String = sdp
        .lines()
        .filter(|line| !line.starts_with("a=crypto:"))
        .collect::<Vec<_>>()
        .join("\r\n");
    out.push_str("\r\n");
    out
}

/// The far end's side of a connected call.
pub(crate) struct FarCall {
    pub(crate) media: MediaSession,
    pub(crate) heard: Heard,
    /// The latest picture the far end decoded from Snak's camera.
    pub(crate) picture: LatestPicture,
}
