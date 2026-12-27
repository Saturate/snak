// Ported from ost (https://github.com/eisbaw/ost, src/calling/sdp.rs at 0892144),
// MIT licensed; ost's notice is in LICENSE-ost next to this crate's Cargo.toml.

//! Minimal SDP answer generator for audio-only calls.
//!
//! Parses enough of the incoming SDP offer to extract ICE credentials and
//! SDES keys, then generates a minimal SDP answer with PCMU codec. Which
//! keys an m-line offers (SDES, or a DTLS `a=fingerprint` and `a=setup`)
//! is read once, by [`offered_keys`], for the answer and for media alike.

use anyhow::{Context, Result};
use base64::Engine;

use crate::dtls::{DtlsRole, Fingerprint, Setup};

/// Extracted fields from the incoming SDP offer.
#[derive(Debug, Clone)]
pub struct SdpOfferInfo {
    pub ice_ufrag: String,
    pub ice_pwd: String,
    /// First crypto line from the offer (we echo it back).
    pub crypto_line: String,
    /// All crypto lines from the offer (for SRTP key extraction).
    pub crypto_lines: Vec<String>,
    /// First candidate address and port from the offer.
    pub candidate_ip: String,
    pub candidate_port: u16,
    /// Video section info (if present in the offer).
    pub video: Option<SdpVideoInfo>,
}

/// Extracted video-specific fields from the SDP offer.
#[derive(Debug, Clone)]
pub struct SdpVideoInfo {
    /// The m-line's port; 0 means the video is refused or turned off.
    pub port: u16,
    pub ice_ufrag: String,
    pub ice_pwd: String,
    pub crypto_lines: Vec<String>,
    pub candidate_ip: String,
    pub candidate_port: u16,
    /// The first H.264 format in the m-line's order, if any.
    pub h264: Option<super::video::H264Format>,
}

/// The first format of `formats` whose rtpmap names H.264 or X-H264UC.
fn pick_h264(formats: &[u8], rtpmaps: &[(u8, String)]) -> Option<super::video::H264Format> {
    formats.iter().find_map(|pt| {
        let (_, name) = rtpmaps.iter().find(|(p, _)| p == pt)?;
        let codec = name.split('/').next()?;
        let microsoft_svc = codec.eq_ignore_ascii_case("X-H264UC");
        (microsoft_svc || codec.eq_ignore_ascii_case("H264")).then_some(super::video::H264Format {
            payload_type: *pt,
            microsoft_svc,
        })
    })
}

/// Parse the SDP offer blob to extract ICE credentials, crypto, and candidates.
///
/// Takes plain SDP: the Teams web client sends and receives it uncompressed,
/// so ost's `sdp_compress` and its dictionary aren't ported (#61).
pub fn parse_sdp_offer(blob: &str) -> Result<SdpOfferInfo> {
    let mut ice_ufrag = String::new();
    let mut ice_pwd = String::new();
    let mut crypto_line = String::new();
    let mut crypto_lines = Vec::new();
    let mut candidate_ip = String::new();
    let mut candidate_port: u16 = 0;

    // Video section fields
    let mut vid_ice_ufrag = String::new();
    let mut vid_ice_pwd = String::new();
    let mut vid_crypto_lines = Vec::new();
    let mut vid_candidate_ip = String::new();
    let mut vid_candidate_port: u16 = 0;
    let mut vid_formats: Vec<u8> = Vec::new();
    let mut vid_port: u16 = 0;
    let mut vid_rtpmaps: Vec<(u8, String)> = Vec::new();
    let mut has_video = false;

    #[derive(PartialEq)]
    enum Section {
        Session,
        Audio,
        Video,
        Other,
    }
    let mut section = Section::Session;

    for line in blob.lines() {
        let line = line.trim();

        if line.starts_with("m=audio") {
            section = Section::Audio;
        } else if line.starts_with("m=video") {
            section = Section::Video;
            if !has_video {
                vid_port = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|port| port.parse().ok())
                    .unwrap_or(0);
                vid_formats = line
                    .split_whitespace()
                    .skip(3)
                    .filter_map(|pt| pt.parse().ok())
                    .collect();
            }
            has_video = true;
        } else if line.starts_with("m=") {
            section = Section::Other;
        }

        // ICE credentials
        if line.starts_with("a=ice-ufrag:") {
            let val = line.trim_start_matches("a=ice-ufrag:").to_string();
            match section {
                Section::Audio => ice_ufrag = val,
                Section::Video => vid_ice_ufrag = val,
                Section::Session if ice_ufrag.is_empty() => ice_ufrag = val,
                _ => {}
            }
        }
        if line.starts_with("a=ice-pwd:") {
            let val = line.trim_start_matches("a=ice-pwd:").to_string();
            match section {
                Section::Audio => ice_pwd = val,
                Section::Video => vid_ice_pwd = val,
                Section::Session if ice_pwd.is_empty() => ice_pwd = val,
                _ => {}
            }
        }

        if section == Section::Video
            && let Some(map) = line.strip_prefix("a=rtpmap:")
            && let Some((pt, name)) = map.split_once(' ')
            && let Ok(pt) = pt.trim().parse::<u8>()
        {
            vid_rtpmaps.push((pt, name.trim().to_string()));
        }

        // Crypto lines
        if line.starts_with("a=crypto:") || line.starts_with("a=cryptoscale:") {
            if crypto_line.is_empty() {
                crypto_line = line.to_string();
            }
            match section {
                Section::Audio => crypto_lines.push(line.to_string()),
                Section::Video => vid_crypto_lines.push(line.to_string()),
                _ => {}
            }
        }

        // Candidates
        if line.starts_with("a=candidate:") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 6 {
                let ip = parts[4].to_string();
                let port: u16 = parts[5].parse().unwrap_or(0);
                match section {
                    Section::Audio if candidate_ip.is_empty() => {
                        candidate_ip = ip;
                        candidate_port = port;
                    }
                    Section::Video if vid_candidate_ip.is_empty() => {
                        vid_candidate_ip = ip;
                        vid_candidate_port = port;
                    }
                    _ => {}
                }
            }
        }
    }

    if ice_ufrag.is_empty() {
        anyhow::bail!("Could not extract ice-ufrag from SDP offer");
    }

    let video = if has_video {
        Some(SdpVideoInfo {
            port: vid_port,
            ice_ufrag: if vid_ice_ufrag.is_empty() {
                ice_ufrag.clone()
            } else {
                vid_ice_ufrag
            },
            ice_pwd: if vid_ice_pwd.is_empty() {
                ice_pwd.clone()
            } else {
                vid_ice_pwd
            },
            crypto_lines: if vid_crypto_lines.is_empty() {
                crypto_lines.clone()
            } else {
                vid_crypto_lines
            },
            candidate_ip: if vid_candidate_ip.is_empty() {
                candidate_ip.clone()
            } else {
                vid_candidate_ip
            },
            candidate_port: if vid_candidate_port == 0 {
                candidate_port
            } else {
                vid_candidate_port
            },
            h264: pick_h264(&vid_formats, &vid_rtpmaps),
        })
    } else {
        None
    };

    Ok(SdpOfferInfo {
        ice_ufrag,
        ice_pwd,
        crypto_line,
        crypto_lines,
        candidate_ip,
        candidate_port,
        video,
    })
}

/// Generate a minimal SDP answer for audio-only with PCMU codec.
///
/// `local_ip` is the local IP address to put in the SDP.
/// `local_port` is the actual UDP port we are listening on (0 for placeholder).
/// `offer` is the parsed offer info (we echo back ICE credentials and crypto).
pub fn generate_sdp_answer(local_ip: &str, offer: &SdpOfferInfo) -> String {
    generate_sdp_answer_with_port(local_ip, 20000, offer)
}

/// Generate SDP answer with a specific local port.
pub fn generate_sdp_answer_with_port(
    local_ip: &str,
    local_port: u16,
    _offer: &SdpOfferInfo,
) -> String {
    let our_ufrag = generate_ice_ufrag();
    let our_pwd = generate_ice_pwd();
    let our_crypto_key = generate_srtp_key();
    let port = local_port;

    let mut sdp = String::new();

    // Session level
    sdp.push_str("v=0\r\n");
    sdp.push_str(&format!("o=- 0 0 IN IP4 {}\r\n", local_ip));
    sdp.push_str("s=session\r\n");
    sdp.push_str(&format!("c=IN IP4 {}\r\n", local_ip));
    sdp.push_str("t=0 0\r\n");

    // Audio media line — PCMU only (payload type 0)
    sdp.push_str(&format!("m=audio {} RTP/SAVP 0\r\n", port));
    sdp.push_str("a=rtpmap:0 PCMU/8000\r\n");
    sdp.push_str("a=sendrecv\r\n");
    sdp.push_str("a=rtcp-mux\r\n");
    sdp.push_str("a=label:main-audio\r\n");
    sdp.push_str("a=x-source:main-audio\r\n");

    // ICE credentials (our own)
    sdp.push_str(&format!("a=ice-ufrag:{}\r\n", our_ufrag));
    sdp.push_str(&format!("a=ice-pwd:{}\r\n", our_pwd));

    // Host candidate
    sdp.push_str(&format!(
        "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
        local_ip, port
    ));

    // SRTP crypto — use standard crypto line
    sdp.push_str(&format!(
        "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31\r\n",
        our_crypto_key
    ));

    sdp
}

/// Generate an SDP answer and return it along with the crypto line we included.
///
/// This is needed so the caller can extract SRTP keying material for the local side.
pub fn generate_sdp_answer_with_crypto(
    local_ip: &str,
    local_port: u16,
    _offer: &SdpOfferInfo,
) -> (String, String) {
    let our_ufrag = generate_ice_ufrag();
    let our_pwd = generate_ice_pwd();
    let our_crypto_key = generate_srtp_key();
    let port = local_port;

    let crypto_line = format!(
        "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
        our_crypto_key
    );

    let mut sdp = String::new();
    sdp.push_str("v=0\r\n");
    sdp.push_str(&format!("o=- 0 0 IN IP4 {}\r\n", local_ip));
    sdp.push_str("s=session\r\n");
    sdp.push_str(&format!("c=IN IP4 {}\r\n", local_ip));
    sdp.push_str("t=0 0\r\n");
    sdp.push_str(&format!("m=audio {} RTP/SAVP 0\r\n", port));
    sdp.push_str("a=rtpmap:0 PCMU/8000\r\n");
    sdp.push_str("a=ptime:20\r\n");
    sdp.push_str("a=sendrecv\r\n");
    sdp.push_str("a=rtcp-mux\r\n");
    sdp.push_str("a=label:main-audio\r\n");
    sdp.push_str("a=x-source:main-audio\r\n");
    sdp.push_str(&format!("a=ice-ufrag:{}\r\n", our_ufrag));
    sdp.push_str(&format!("a=ice-pwd:{}\r\n", our_pwd));
    sdp.push_str(&format!(
        "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
        local_ip, port
    ));
    sdp.push_str(&crypto_line);
    sdp.push_str("\r\n");

    (sdp, crypto_line)
}

/// Generate a random 4-character ICE ufrag.
pub fn generate_ice_ufrag() -> String {
    use std::fmt::Write;
    let bytes: [u8; 3] = rand_bytes();
    let mut s = String::with_capacity(4);
    for b in &bytes {
        write!(s, "{:02x}", b).unwrap();
    }
    s.truncate(4);
    s
}

/// Generate a random 24-character ICE password using only alphanumeric characters.
///
/// RFC 5245 requires ice-pwd to be 22-256 ice-chars. We use hex encoding
/// to avoid any special characters (`+`, `/`, `=`) that some SDP parsers reject.
pub fn generate_ice_pwd() -> String {
    let bytes: [u8; 12] = rand_bytes();
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Generate a random 30-byte base64 SRTP master key.
fn generate_srtp_key() -> String {
    let bytes: [u8; 30] = rand_bytes();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Generate cryptographically secure random bytes via OS CSPRNG.
fn rand_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).expect("OS CSPRNG failed");
    buf
}

/// Generate SDP answer with crypto, including a video section if the offer has video.
///
/// Returns (sdp_answer, audio_crypto_line, video_crypto_line).
/// The video_crypto_line is None if the offer had no video.
pub fn generate_sdp_answer_with_video(
    local_ip: &str,
    audio_port: u16,
    video_port: u16,
    offer: &SdpOfferInfo,
) -> (String, String, Option<String>) {
    let our_ufrag = generate_ice_ufrag();
    let our_pwd = generate_ice_pwd();
    let our_crypto_key = generate_srtp_key();

    let audio_crypto_line = format!(
        "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
        our_crypto_key
    );

    let mut sdp = String::new();
    sdp.push_str("v=0\r\n");
    sdp.push_str(&format!("o=- 0 0 IN IP4 {}\r\n", local_ip));
    sdp.push_str("s=session\r\n");
    sdp.push_str(&format!("c=IN IP4 {}\r\n", local_ip));
    sdp.push_str("t=0 0\r\n");

    // Video bandwidth hint at session level (if video present)
    if offer.video.is_some() {
        sdp.push_str("a=x-mediabw:main-video send=2000;recv=2000\r\n");
    }

    // Audio section
    sdp.push_str(&format!("m=audio {} RTP/SAVP 0\r\n", audio_port));
    sdp.push_str("a=rtpmap:0 PCMU/8000\r\n");
    sdp.push_str("a=ptime:20\r\n");
    sdp.push_str("a=sendrecv\r\n");
    sdp.push_str("a=rtcp-mux\r\n");
    sdp.push_str("a=label:main-audio\r\n");
    sdp.push_str("a=x-source:main-audio\r\n");
    sdp.push_str(&format!("a=ice-ufrag:{}\r\n", our_ufrag));
    sdp.push_str(&format!("a=ice-pwd:{}\r\n", our_pwd));
    sdp.push_str(&format!(
        "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
        local_ip, audio_port
    ));
    sdp.push_str(&audio_crypto_line);
    sdp.push_str("\r\n");

    // Video section (if offer includes video)
    let video_crypto_line = if offer.video.is_some() {
        let vid_ufrag = generate_ice_ufrag();
        let vid_pwd = generate_ice_pwd();
        let vid_crypto_key = generate_srtp_key();
        let vid_crypto = format!(
            "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
            vid_crypto_key
        );

        sdp.push_str(&format!("m=video {} RTP/SAVP 122 121 123\r\n", video_port));
        sdp.push_str("a=rtpmap:122 X-H264UC/90000\r\n");
        sdp.push_str("a=fmtp:122 packetization-mode=1;mst-mode=NI-TC\r\n");
        sdp.push_str("a=rtpmap:121 x-rtvc1/90000\r\n");
        sdp.push_str("a=rtpmap:123 x-ulpfecuc/90000\r\n");
        sdp.push_str("a=rtcp-fb:* x-message app send:src,x-pli recv:src,x-pli\r\n");
        sdp.push_str("a=rtcp-rsize\r\n");
        sdp.push_str("a=sendrecv\r\n");
        sdp.push_str("a=rtcp-mux\r\n");
        sdp.push_str("a=label:main-video\r\n");
        sdp.push_str("a=x-source:main-video\r\n");
        sdp.push_str(&format!("a=ice-ufrag:{}\r\n", vid_ufrag));
        sdp.push_str(&format!("a=ice-pwd:{}\r\n", vid_pwd));
        sdp.push_str(&format!(
            "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
            local_ip, video_port
        ));
        sdp.push_str(&vid_crypto);
        sdp.push_str("\r\n");

        Some(vid_crypto)
    } else {
        None
    };

    (sdp, audio_crypto_line, video_crypto_line)
}

/// Result of SDP answer generation, including ICE credentials and crypto lines.
#[derive(Debug, Clone)]
pub struct SdpAnswerResult {
    pub sdp: String,
    pub audio_crypto_line: String,
    pub video_crypto_line: Option<String>,
    pub audio_ice_ufrag: String,
    pub audio_ice_pwd: String,
    pub video_ice_ufrag: Option<String>,
    pub video_ice_pwd: Option<String>,
}

/// Generate SDP answer with video support, returning ICE credentials for connectivity checks.
///
/// If `local_candidates` is provided, they are included in the audio section.
/// If `video_candidates` is provided, they are included in the video section.
pub fn generate_sdp_answer_full(
    local_ip: &str,
    audio_port: u16,
    video_port: u16,
    offer: &SdpOfferInfo,
    local_candidates: &[super::ice::IceCandidate],
    video_candidates: &[super::ice::IceCandidate],
) -> SdpAnswerResult {
    let our_ufrag = generate_ice_ufrag();
    let our_pwd = generate_ice_pwd();
    let our_crypto_key = generate_srtp_key();

    let audio_crypto_line = format!(
        "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
        our_crypto_key
    );

    let mut sdp = String::new();
    sdp.push_str("v=0\r\n");
    sdp.push_str(&format!("o=- 0 0 IN IP4 {}\r\n", local_ip));
    sdp.push_str("s=session\r\n");
    sdp.push_str(&format!("c=IN IP4 {}\r\n", local_ip));
    sdp.push_str("t=0 0\r\n");

    if offer.video.is_some() {
        sdp.push_str("a=x-mediabw:main-video send=2000;recv=2000\r\n");
    }

    // Audio section
    sdp.push_str(&format!("m=audio {} RTP/SAVP 0\r\n", audio_port));
    sdp.push_str("a=rtpmap:0 PCMU/8000\r\n");
    sdp.push_str("a=ptime:20\r\n");
    sdp.push_str("a=sendrecv\r\n");
    sdp.push_str("a=rtcp-mux\r\n");
    sdp.push_str("a=label:main-audio\r\n");
    sdp.push_str("a=x-source:main-audio\r\n");
    sdp.push_str(&format!("a=ice-ufrag:{}\r\n", our_ufrag));
    sdp.push_str(&format!("a=ice-pwd:{}\r\n", our_pwd));

    // Include gathered candidates
    if local_candidates.is_empty() {
        // Fallback: single host candidate
        sdp.push_str(&format!(
            "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
            local_ip, audio_port
        ));
    } else {
        for c in local_candidates {
            sdp.push_str(&format!("a={}\r\n", c.to_sdp_line()));
        }
    }

    sdp.push_str(&audio_crypto_line);
    sdp.push_str("\r\n");

    // Video section
    let (video_crypto_line, video_ice_ufrag, video_ice_pwd) = if offer.video.is_some() {
        let vid_ufrag = generate_ice_ufrag();
        let vid_pwd = generate_ice_pwd();
        let vid_crypto_key = generate_srtp_key();
        let vid_crypto = format!(
            "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
            vid_crypto_key
        );

        sdp.push_str(&format!("m=video {} RTP/SAVP 122 121 123\r\n", video_port));
        sdp.push_str("a=rtpmap:122 X-H264UC/90000\r\n");
        sdp.push_str("a=fmtp:122 packetization-mode=1;mst-mode=NI-TC\r\n");
        sdp.push_str("a=rtpmap:121 x-rtvc1/90000\r\n");
        sdp.push_str("a=rtpmap:123 x-ulpfecuc/90000\r\n");
        sdp.push_str("a=rtcp-fb:* x-message app send:src,x-pli recv:src,x-pli\r\n");
        sdp.push_str("a=rtcp-rsize\r\n");
        sdp.push_str("a=sendrecv\r\n");
        sdp.push_str("a=rtcp-mux\r\n");
        sdp.push_str("a=label:main-video\r\n");
        sdp.push_str("a=x-source:main-video\r\n");
        sdp.push_str(&format!("a=ice-ufrag:{}\r\n", vid_ufrag));
        sdp.push_str(&format!("a=ice-pwd:{}\r\n", vid_pwd));

        if video_candidates.is_empty() {
            sdp.push_str(&format!(
                "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
                local_ip, video_port
            ));
        } else {
            for c in video_candidates {
                sdp.push_str(&format!("a={}\r\n", c.to_sdp_line()));
            }
        }

        sdp.push_str(&vid_crypto);
        sdp.push_str("\r\n");

        (Some(vid_crypto), Some(vid_ufrag), Some(vid_pwd))
    } else {
        (None, None, None)
    };

    SdpAnswerResult {
        sdp,
        audio_crypto_line,
        video_crypto_line,
        audio_ice_ufrag: our_ufrag,
        audio_ice_pwd: our_pwd,
        video_ice_ufrag,
        video_ice_pwd,
    }
}

/// The DTLS lines an offer of ours carries next to its SDES key.
#[derive(Debug, Clone, Copy)]
pub struct OfferDtls<'a> {
    pub fingerprint: &'a Fingerprint,
    /// `actpass` lets the answer pick; `active` commits us to the client
    /// role, as the web client's acceptance does.
    pub setup: Setup,
}

fn push_offer_dtls(sdp: &mut String, dtls: Option<OfferDtls<'_>>) {
    if let Some(dtls) = dtls {
        push_dtls(sdp, dtls.fingerprint, dtls.setup);
    }
}

fn push_dtls(sdp: &mut String, fingerprint: &Fingerprint, setup: Setup) {
    sdp.push_str(&format!("a=fingerprint:{}\r\n", fingerprint.sdp_value()));
    sdp.push_str(&format!("a=setup:{}\r\n", setup.as_str()));
}

/// Result of SDP offer generation (for outgoing calls).
#[derive(Debug, Clone)]
pub struct SdpOfferResult {
    pub sdp: String,
    pub crypto_line: String,
    pub ice_ufrag: String,
    pub ice_pwd: String,
}

/// Generate an SDP offer for an outgoing audio-only call (PCMU), with an
/// SDES key and, given `dtls`, a DTLS fingerprint too, so the answer can
/// take either.
pub fn generate_sdp_offer(
    local_ip: &str,
    local_port: u16,
    ice_ufrag: &str,
    ice_pwd: &str,
    candidates: &[super::ice::IceCandidate],
    dtls: Option<OfferDtls<'_>>,
) -> SdpOfferResult {
    let crypto_key = generate_srtp_key();
    let crypto_line = format!(
        "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
        crypto_key
    );

    let mut sdp = String::new();
    sdp.push_str("v=0\r\n");
    sdp.push_str(&format!("o=- 0 0 IN IP4 {}\r\n", local_ip));
    sdp.push_str("s=session\r\n");
    sdp.push_str(&format!("c=IN IP4 {}\r\n", local_ip));
    sdp.push_str("t=0 0\r\n");
    sdp.push_str(&format!("m=audio {} RTP/SAVP 0\r\n", local_port));
    sdp.push_str("a=rtpmap:0 PCMU/8000\r\n");
    sdp.push_str("a=ptime:20\r\n");
    sdp.push_str("a=sendrecv\r\n");
    sdp.push_str("a=rtcp-mux\r\n");
    sdp.push_str("a=label:main-audio\r\n");
    sdp.push_str("a=x-source:main-audio\r\n");
    sdp.push_str(&format!("a=ice-ufrag:{}\r\n", ice_ufrag));
    sdp.push_str(&format!("a=ice-pwd:{}\r\n", ice_pwd));

    if candidates.is_empty() {
        sdp.push_str(&format!(
            "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
            local_ip, local_port
        ));
    } else {
        for c in candidates {
            sdp.push_str(&format!("a={}\r\n", c.to_sdp_line()));
        }
    }

    sdp.push_str(&crypto_line);
    sdp.push_str("\r\n");
    push_offer_dtls(&mut sdp, dtls);

    SdpOfferResult {
        sdp,
        crypto_line,
        ice_ufrag: ice_ufrag.to_string(),
        ice_pwd: ice_pwd.to_string(),
    }
}

/// `offer` with a video m-line that offers no video (port 0, inactive), so
/// an audio-only offer keeps the audio-then-video layout clients that
/// always offer video expect.
pub fn with_refused_video(offer: &str) -> String {
    let mut sdp = offer.to_string();
    if !sdp.ends_with("\r\n") {
        sdp.push_str("\r\n");
    }
    sdp.push_str("m=video 0 RTP/SAVP 107\r\n");
    sdp.push_str("a=rtpmap:107 H264/90000\r\n");
    sdp.push_str("a=inactive\r\n");
    sdp
}

/// Result of audio+video SDP generation (used for both offer and answer).
#[derive(Debug, Clone)]
pub struct AvSdpResult {
    pub sdp: String,
    pub audio_crypto_line: String,
    pub video_crypto_line: String,
    pub audio_ufrag: String,
    pub audio_pwd: String,
    pub video_ufrag: String,
    pub video_pwd: String,
}

/// Parameters for audio+video SDP generation.
pub struct AvSdpParams<'a> {
    pub local_ip: &'a str,
    pub audio_port: u16,
    pub video_port: u16,
    pub audio_ufrag: &'a str,
    pub audio_pwd: &'a str,
    pub video_ufrag: &'a str,
    pub video_pwd: &'a str,
    pub audio_candidates: &'a [super::ice::IceCandidate],
    pub video_candidates: &'a [super::ice::IceCandidate],
    /// Base SSRC for the video x-ssrc-range attribute.
    pub video_ssrc_base: u32,
    /// SSRC for audio x-ssrc-range attribute.
    pub audio_ssrc: u32,
    /// DTLS lines for both m-lines, next to their SDES keys.
    pub dtls: Option<OfferDtls<'a>>,
}

/// Generate an SDP offer with both audio (PCMU) and video (H.264) m-lines.
///
/// Teams uses separate transports per media (no BUNDLE) — each m-line gets its
/// own ICE credentials, port, and SRTP crypto key.
pub fn generate_av_sdp_offer(p: &AvSdpParams) -> AvSdpResult {
    let audio_crypto_key = generate_srtp_key();
    let audio_crypto_line = format!(
        "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
        audio_crypto_key
    );
    let video_crypto_key = generate_srtp_key();
    let video_crypto_line = format!(
        "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
        video_crypto_key
    );
    let mut sdp = String::new();

    // Session level
    sdp.push_str("v=0\r\n");
    sdp.push_str(&format!("o=- 0 0 IN IP4 {}\r\n", p.local_ip));
    sdp.push_str("s=session\r\n");
    sdp.push_str(&format!("c=IN IP4 {}\r\n", p.local_ip));
    sdp.push_str("b=CT:99980\r\n");
    sdp.push_str("t=0 0\r\n");
    sdp.push_str("a=x-mediabw:main-video send=12000;recv=12000\r\n");

    // Audio m-line
    sdp.push_str(&format!("m=audio {} RTP/SAVP 0\r\n", p.audio_port));
    sdp.push_str(&format!(
        "a=x-ssrc-range:{}-{}\r\n",
        p.audio_ssrc, p.audio_ssrc
    ));
    sdp.push_str("a=rtcp-fb:* x-message app send:dsh recv:dsh\r\n");
    sdp.push_str("a=rtcp-rsize\r\n");
    sdp.push_str("a=mid:0\r\n");
    sdp.push_str("a=rtpmap:0 PCMU/8000\r\n");
    sdp.push_str("a=ptime:20\r\n");
    sdp.push_str("a=sendrecv\r\n");
    sdp.push_str("a=rtcp-mux\r\n");
    sdp.push_str("a=label:main-audio\r\n");
    sdp.push_str("a=x-source:main-audio\r\n");
    sdp.push_str(&format!("a=ice-ufrag:{}\r\n", p.audio_ufrag));
    sdp.push_str(&format!("a=ice-pwd:{}\r\n", p.audio_pwd));

    if p.audio_candidates.is_empty() {
        sdp.push_str(&format!(
            "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
            p.local_ip, p.audio_port
        ));
    } else {
        for c in p.audio_candidates {
            sdp.push_str(&format!("a={}\r\n", c.to_sdp_line()));
        }
    }

    sdp.push_str(&audio_crypto_line);
    sdp.push_str("\r\n");
    push_offer_dtls(&mut sdp, p.dtls);

    // Video m-line — X-H264UC (Teams proprietary H.264 SVC variant)
    sdp.push_str(&format!(
        "m=video {} RTP/SAVP 122 121 123\r\n",
        p.video_port
    ));
    sdp.push_str("a=mid:1\r\n");
    sdp.push_str("a=rtpmap:122 X-H264UC/90000\r\n");
    sdp.push_str("a=fmtp:122 packetization-mode=1;mst-mode=NI-TC\r\n");
    sdp.push_str("a=rtpmap:121 x-rtvc1/90000\r\n");
    sdp.push_str("a=rtpmap:123 x-ulpfecuc/90000\r\n");
    sdp.push_str("a=rtcp-fb:* x-message app send:src,x-pli recv:src,x-pli\r\n");
    sdp.push_str("a=rtcp-rsize\r\n");
    sdp.push_str(&format!(
        "a=x-ssrc-range:{}-{}\r\n",
        p.video_ssrc_base,
        p.video_ssrc_base
            .saturating_add(super::video::VIDEO_SSRC_RANGE_SIZE - 1)
    ));
    sdp.push_str("a=x-caps:121 263:320:240:15.0:250000:1;4359:176:144:15.0:100000:1\r\n");
    sdp.push_str("a=sendrecv\r\n");
    sdp.push_str("a=rtcp-mux\r\n");
    sdp.push_str("a=label:main-video\r\n");
    sdp.push_str("a=x-source:main-video\r\n");
    sdp.push_str(&format!("a=ice-ufrag:{}\r\n", p.video_ufrag));
    sdp.push_str(&format!("a=ice-pwd:{}\r\n", p.video_pwd));

    if p.video_candidates.is_empty() {
        sdp.push_str(&format!(
            "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
            p.local_ip, p.video_port
        ));
    } else {
        for c in p.video_candidates {
            sdp.push_str(&format!("a={}\r\n", c.to_sdp_line()));
        }
    }

    sdp.push_str(&video_crypto_line);
    sdp.push_str("\r\n");
    push_offer_dtls(&mut sdp, p.dtls);

    AvSdpResult {
        sdp,
        audio_crypto_line,
        video_crypto_line,
        audio_ufrag: p.audio_ufrag.to_string(),
        audio_pwd: p.audio_pwd.to_string(),
        video_ufrag: p.video_ufrag.to_string(),
        video_pwd: p.video_pwd.to_string(),
    }
}

/// Generate an SDP answer with both audio and video m-lines (for self-call incoming leg).
///
/// Produces fresh ICE credentials and SRTP keys for both media types.
pub fn generate_av_sdp_answer(
    local_ip: &str,
    audio_port: u16,
    video_port: u16,
    audio_candidates: &[super::ice::IceCandidate],
    video_candidates: &[super::ice::IceCandidate],
) -> AvSdpResult {
    let audio_ufrag = generate_ice_ufrag();
    let audio_pwd = generate_ice_pwd();
    let video_ufrag = generate_ice_ufrag();
    let video_pwd = generate_ice_pwd();

    let video_ssrc_base = u32::from_be_bytes(rand_bytes());
    let audio_ssrc = u32::from_be_bytes(rand_bytes());

    generate_av_sdp_offer(&AvSdpParams {
        local_ip,
        audio_port,
        video_port,
        audio_ufrag: &audio_ufrag,
        audio_pwd: &audio_pwd,
        video_ufrag: &video_ufrag,
        video_pwd: &video_pwd,
        audio_candidates,
        video_candidates,
        video_ssrc_base,
        audio_ssrc,
        dtls: None,
    })
}

/// A fresh SDES crypto line in the form every generator here writes.
pub fn generate_crypto_line() -> String {
    format!(
        "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{}|2^31",
        generate_srtp_key()
    )
}

/// Our side of one media transport. Answers repeat it unchanged, so a
/// renegotiation keeps the call on the same port, ICE credentials and key.
#[derive(Clone, Copy)]
pub struct LocalMedia<'a> {
    pub port: u16,
    pub ufrag: &'a str,
    pub pwd: &'a str,
    /// Our SDES line; answers swap its tag for the offered line's. `None`
    /// answers DTLS offers only.
    pub crypto_line: Option<&'a str>,
    /// Our DTLS side; `None` answers SDES offers only.
    pub dtls: Option<LocalDtls<'a>>,
    pub candidates: &'a [super::ice::IceCandidate],
    pub ssrc: Option<u32>,
}

/// Our DTLS side of one media transport.
#[derive(Debug, Clone, Copy)]
pub struct LocalDtls<'a> {
    pub fingerprint: &'a Fingerprint,
    /// The role of the association running on this transport, which an
    /// offer that leaves the role open keeps.
    pub role: Option<DtlsRole>,
}

/// How an answer keys one m-line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerKeying {
    /// Our SDES line, tagged as the offered one it answers.
    Sdes(String),
    /// Our fingerprint, and the role our `a=setup` takes.
    Dtls(DtlsRole),
}

/// What [`generate_sdp_answer_to`] answers with.
#[derive(Clone, Copy)]
pub struct AnswerParams<'a> {
    pub local_ip: &'a str,
    pub audio: LocalMedia<'a>,
    /// `None` refuses video even when it is offered.
    pub video: Option<LocalMedia<'a>>,
}

struct OfferedMedia {
    kind: String,
    port: u16,
    proto: String,
    formats: Vec<String>,
    mid: Option<String>,
    rtpmaps: Vec<(u8, String)>,
    crypto: Vec<String>,
    direction: Option<&'static str>,
    /// The m-line's `a=fingerprint` values, or the session's.
    fingerprints: Vec<String>,
    /// The m-line's first `a=setup`, or the session's.
    setup: Option<Setup>,
}

/// What one m-line offers for keys.
#[derive(Debug, Clone, Default)]
pub struct OfferedKeys {
    /// The SDES line [`select_crypto`] picks.
    pub crypto: Option<String>,
    /// The first listed fingerprint Snak can check (SHA-256).
    pub fingerprint: Option<Fingerprint>,
    /// Some fingerprint is listed, checkable or not.
    pub lists_fingerprint: bool,
    /// `None` when the SDP leaves it out; see [`Setup::WHEN_MISSING`].
    pub setup: Option<Setup>,
}

impl OfferedMedia {
    fn keys(&self) -> OfferedKeys {
        OfferedKeys {
            crypto: select_crypto(&self.crypto).map(str::to_string),
            fingerprint: self
                .fingerprints
                .iter()
                .find_map(|value| Fingerprint::parse(value).ok()),
            lists_fingerprint: !self.fingerprints.is_empty(),
            setup: self.setup,
        }
    }

    fn is_live_audio(&self) -> bool {
        self.kind == "audio" && self.port != 0 && self.formats.iter().any(|f| f == "0")
    }

    fn live_h264(&self) -> Option<super::video::H264Format> {
        let formats: Vec<u8> = self.formats.iter().filter_map(|f| f.parse().ok()).collect();
        (self.kind == "video" && self.port != 0)
            .then(|| pick_h264(&formats, &self.rtpmaps))
            .flatten()
    }
}

/// A kind of SRTP keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Sdes,
    Dtls,
}

/// Which side of an exchange an SDP is, which decides how its `a=setup`
/// reads: an offer may leave the role open, an answer may not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exchange {
    Offer,
    Answer,
}

impl OfferedKeys {
    /// Whether these give keys, taking only `only` when set: a usable SDES
    /// line, or a checkable fingerprint with a role, read as `exchange`.
    pub fn usable(&self, only: Option<KeyKind>, exchange: Exchange) -> bool {
        let role = match exchange {
            Exchange::Offer => DtlsRole::answering(self.setup, None),
            Exchange::Answer => DtlsRole::from_answer(self.setup),
        };
        let sdes = only != Some(KeyKind::Dtls) && self.crypto.is_some();
        let dtls = only != Some(KeyKind::Sdes) && self.fingerprint.is_some() && role.is_some();
        sdes || dtls
    }
}

/// The keys offered on the m-line an answer takes for `kind`: the first
/// live audio m-line with PCMU, or the first live video m-line with H.264,
/// whose keys are usable taking only `only` and reading `sdp` as
/// `exchange`, as [`generate_sdp_answer_to`] chooses it for an offer.
pub fn offered_keys(
    sdp: &str,
    kind: &str,
    only: Option<KeyKind>,
    exchange: Exchange,
) -> Option<OfferedKeys> {
    offered_media(sdp)
        .iter()
        .filter(|s| match kind {
            "audio" => s.is_live_audio(),
            "video" => s.live_h264().is_some(),
            _ => false,
        })
        .map(OfferedMedia::keys)
        .find(|keys| keys.usable(only, exchange))
}

const DIRECTIONS: [&str; 4] = ["sendrecv", "sendonly", "recvonly", "inactive"];
const CRYPTO_SUITE: &str = "AES_CM_128_HMAC_SHA1_80";

fn offered_media(offer: &str) -> Vec<OfferedMedia> {
    let mut sections: Vec<OfferedMedia> = Vec::new();
    let mut session_fingerprints = Vec::new();
    let mut session_setup = None;
    for line in offer.lines().map(str::trim) {
        if let Some(m) = line.strip_prefix("m=") {
            let mut parts = m.split_whitespace();
            let kind = parts.next().unwrap_or_default().to_string();
            let port = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
            let proto = parts.next().unwrap_or("RTP/SAVP").to_string();
            sections.push(OfferedMedia {
                kind,
                port,
                proto,
                formats: parts.map(str::to_string).collect(),
                mid: None,
                rtpmaps: Vec::new(),
                crypto: Vec::new(),
                direction: None,
                fingerprints: Vec::new(),
                setup: None,
            });
            continue;
        }
        let Some(section) = sections.last_mut() else {
            if let Some(value) = line.strip_prefix("a=fingerprint:") {
                session_fingerprints.push(value.trim().to_string());
            } else if let Some(value) = line.strip_prefix("a=setup:") {
                session_setup = session_setup.or(Setup::parse(value));
            }
            continue;
        };
        if let Some(value) = line.strip_prefix("a=fingerprint:") {
            section.fingerprints.push(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("a=setup:") {
            section.setup = section.setup.or(Setup::parse(value));
        } else if let Some(mid) = line.strip_prefix("a=mid:") {
            section.mid = Some(mid.trim().to_string());
        } else if line.starts_with("a=crypto:") {
            section.crypto.push(line.to_string());
        } else if let Some(direction) = line
            .strip_prefix("a=")
            .and_then(|a| DIRECTIONS.into_iter().find(|d| *d == a))
        {
            section.direction = Some(direction);
        } else if let Some(map) = line.strip_prefix("a=rtpmap:")
            && let Some((pt, name)) = map.split_once(' ')
            && let Ok(pt) = pt.trim().parse::<u8>()
        {
            section.rtpmaps.push((pt, name.trim().to_string()));
        }
    }
    for section in &mut sections {
        if section.fingerprints.is_empty() {
            section.fingerprints.clone_from(&session_fingerprints);
        }
        section.setup = section.setup.or(session_setup);
    }
    sections
}

/// The direction an answer takes for an offered one (RFC 3264 6.1).
fn answer_direction(offered: Option<&str>) -> &'static str {
    match offered {
        Some("sendonly") => "recvonly",
        Some("recvonly") => "sendonly",
        Some("inactive") => "inactive",
        _ => "sendrecv",
    }
}

fn crypto_tag(line: &str) -> Option<&str> {
    line.strip_prefix("a=crypto:")?.split_whitespace().next()
}

fn has_mki(line: &str) -> bool {
    line.split_whitespace()
        .find_map(|t| t.strip_prefix("inline:"))
        .is_some_and(|key| key.split('|').any(|part| part.contains(':')))
}

/// The offered SDES line Snak decrypts with and answers: the first with
/// [`CRYPTO_SUITE`] and a key that parses, preferring one without an MKI,
/// since Snak's SRTP doesn't carry one.
pub fn select_crypto(lines: &[String]) -> Option<&str> {
    let usable: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|line| {
            line.starts_with("a=crypto:")
                && line.split_whitespace().any(|t| t == CRYPTO_SUITE)
                && crate::srtp::parse_crypto_line(line).is_ok()
        })
        .collect();
    usable
        .iter()
        .find(|line| !has_mki(line))
        .or_else(|| usable.first())
        .copied()
}

/// Our crypto line with the tag of the offered line it answers.
fn answer_crypto(ours: &str, offered: &str) -> Result<String> {
    let tag = crypto_tag(offered).context("offered crypto line has no tag")?;
    let rest = ours
        .strip_prefix("a=crypto:")
        .and_then(|r| r.split_once(' '))
        .map(|(_, rest)| rest)
        .context("our crypto line is malformed")?;
    Ok(format!("a=crypto:{tag} {rest}"))
}

/// Whether `answer` accepts a video m-line (one with a port other than 0).
pub fn accepts_video(answer: &str) -> bool {
    answer.lines().any(|line| {
        line.strip_prefix("m=video ")
            .and_then(|rest| rest.split_whitespace().next())
            .is_some_and(|port| port != "0")
    })
}

/// How to key an answer to `section` from `media`: SDES when both sides
/// have a usable key, since it needs no handshake, else DTLS when the
/// offer's fingerprint is one Snak can check. A `media` that carries one
/// kind only (a running stream keeps its kind) answers with that or not
/// at all. Succeeds exactly when [`OfferedKeys::usable`] holds for the
/// kinds `media` carries, read as an offer, so [`offered_keys`] finds the
/// same m-line.
fn answer_keying(section: &OfferedMedia, media: &LocalMedia) -> Result<AnswerKeying, &'static str> {
    let offered = section.keys();
    if let (Some(ours), Some(theirs)) = (media.crypto_line, offered.crypto.as_deref()) {
        return answer_crypto(ours, theirs)
            .map(AnswerKeying::Sdes)
            .map_err(|_| "our SDES line is malformed");
    }
    let Some(dtls) = media.dtls else {
        return Err("no usable SDES key (DTLS only?)");
    };
    let Some(_) = offered.fingerprint else {
        return Err(if offered.lists_fingerprint {
            "a DTLS fingerprint Snak can't check"
        } else if media.crypto_line.is_some() {
            "neither a usable SDES key nor a DTLS fingerprint"
        } else {
            "no DTLS fingerprint (SDES only?)"
        });
    };
    DtlsRole::answering(offered.setup, dtls.role)
        .map(AnswerKeying::Dtls)
        .ok_or("a DTLS setup that holds the connection")
}

/// The protocol an accepted m-line answers with: the offered one when it
/// is RTP over UDP with SRTP (`RTP/SAVP`, `UDP/TLS/RTP/SAVPF` and kin),
/// else `RTP/SAVP`, as Snak sends media over UDP only.
fn answer_proto(offered: &str) -> &str {
    const UDP_SRTP: [&str; 4] = [
        "RTP/SAVP",
        "RTP/SAVPF",
        "UDP/TLS/RTP/SAVP",
        "UDP/TLS/RTP/SAVPF",
    ];
    UDP_SRTP
        .into_iter()
        .find(|p| *p == offered)
        .unwrap_or("RTP/SAVP")
}

fn push_transport(sdp: &mut String, local_ip: &str, media: &LocalMedia, keying: &AnswerKeying) {
    sdp.push_str(&format!("a=ice-ufrag:{}\r\n", media.ufrag));
    sdp.push_str(&format!("a=ice-pwd:{}\r\n", media.pwd));
    if media.candidates.is_empty() {
        sdp.push_str(&format!(
            "a=candidate:1 1 UDP 2130706431 {} {} typ host\r\n",
            local_ip, media.port
        ));
    } else {
        for c in media.candidates {
            sdp.push_str(&format!("a={}\r\n", c.to_sdp_line()));
        }
    }
    match (keying, media.dtls) {
        (AnswerKeying::Sdes(crypto), _) => {
            sdp.push_str(crypto);
            sdp.push_str("\r\n");
        }
        (AnswerKeying::Dtls(role), Some(dtls)) => push_dtls(sdp, dtls.fingerprint, role.setup()),
        (AnswerKeying::Dtls(_), None) => {}
    }
}

fn push_mid(sdp: &mut String, mid: Option<&String>) {
    if let Some(mid) = mid {
        sdp.push_str(&format!("a=mid:{mid}\r\n"));
    }
}

fn refuse(sdp: &mut String, section: &OfferedMedia) {
    let formats = if section.formats.is_empty() {
        "0".to_string()
    } else {
        section.formats.join(" ")
    };
    sdp.push_str(&format!(
        "m={} 0 {} {formats}\r\n",
        section.kind, section.proto
    ));
    push_mid(sdp, section.mid.as_ref());
}

/// Answers `offer` m-line for m-line, as RFC 3264 asks: the first live
/// audio m-line with PCMU on our transport, the first video m-line with
/// its first H.264 format when `video` is set, and every other m-line
/// refused with port 0. Directions and the UDP protocol mirror the
/// offer's. Each accepted m-line is keyed as [`AnswerKeying`] says: an SDES
/// line with the tag of the offered line [`select_crypto`] picks, or our
/// fingerprint with the `a=setup` [`DtlsRole::answering`] gives. Fails when
/// the offer has no live audio with PCMU and keys Snak can use, so such a
/// call is turned down before anything is posted.
pub fn generate_sdp_answer_to(offer: &str, p: &AnswerParams) -> Result<String> {
    let sections = offered_media(offer);
    let mut sdp = String::new();
    sdp.push_str("v=0\r\n");
    sdp.push_str(&format!("o=- 0 0 IN IP4 {}\r\n", p.local_ip));
    sdp.push_str("s=session\r\n");
    sdp.push_str(&format!("c=IN IP4 {}\r\n", p.local_ip));
    sdp.push_str("t=0 0\r\n");
    let mut audio_done = false;
    let mut video_done = false;
    let mut audio_problem = None;
    for section in &sections {
        if section.kind == "audio" && !audio_done {
            let keying = if section.port == 0 {
                Err("the offer's audio is turned off".to_string())
            } else if !section.formats.iter().any(|f| f == "0") {
                Err("the offer's audio has no PCMU".to_string())
            } else {
                answer_keying(section, &p.audio).map_err(|e| format!("the offer's audio has {e}"))
            };
            if let Ok(keying) = &keying {
                audio_done = true;
                let audio = &p.audio;
                sdp.push_str(&format!(
                    "m=audio {} {} 0\r\n",
                    audio.port,
                    answer_proto(&section.proto)
                ));
                push_mid(&mut sdp, section.mid.as_ref());
                if let Some(ssrc) = audio.ssrc {
                    sdp.push_str(&format!("a=x-ssrc-range:{ssrc}-{ssrc}\r\n"));
                }
                sdp.push_str("a=rtpmap:0 PCMU/8000\r\n");
                sdp.push_str("a=ptime:20\r\n");
                sdp.push_str(&format!("a={}\r\n", answer_direction(section.direction)));
                sdp.push_str("a=rtcp-mux\r\n");
                sdp.push_str("a=label:main-audio\r\n");
                sdp.push_str("a=x-source:main-audio\r\n");
                push_transport(&mut sdp, p.local_ip, audio, keying);
                continue;
            }
            audio_problem = audio_problem.or(keying.err());
            refuse(&mut sdp, section);
            continue;
        }
        let h264 = section.live_h264().filter(|_| !video_done);
        let keying = p
            .video
            .as_ref()
            .and_then(|video| answer_keying(section, video).ok());
        if let (Some(video), Some(format), Some(keying)) = (p.video.as_ref(), h264, keying) {
            video_done = true;
            let pt = format.payload_type;
            let codec = section
                .rtpmaps
                .iter()
                .find(|(p, _)| *p == pt)
                .map_or("H264/90000", |(_, name)| name.as_str());
            sdp.push_str(&format!(
                "m=video {} {} {pt}\r\n",
                video.port,
                answer_proto(&section.proto)
            ));
            push_mid(&mut sdp, section.mid.as_ref());
            sdp.push_str(&format!("a=rtpmap:{pt} {codec}\r\n"));
            if format.microsoft_svc {
                sdp.push_str(&format!(
                    "a=fmtp:{pt} packetization-mode=1;mst-mode=NI-TC\r\n"
                ));
                sdp.push_str("a=rtcp-fb:* x-message app send:src,x-pli recv:src,x-pli\r\n");
            } else {
                sdp.push_str(&format!("a=fmtp:{pt} packetization-mode=1\r\n"));
                sdp.push_str("a=rtcp-fb:* nack pli\r\n");
            }
            sdp.push_str("a=rtcp-rsize\r\n");
            if let Some(base) = video.ssrc {
                sdp.push_str(&format!(
                    "a=x-ssrc-range:{}-{}\r\n",
                    base,
                    base.saturating_add(super::video::VIDEO_SSRC_RANGE_SIZE - 1)
                ));
            }
            sdp.push_str(&format!("a={}\r\n", answer_direction(section.direction)));
            sdp.push_str("a=rtcp-mux\r\n");
            sdp.push_str("a=label:main-video\r\n");
            sdp.push_str("a=x-source:main-video\r\n");
            push_transport(&mut sdp, p.local_ip, video, &keying);
            continue;
        }
        refuse(&mut sdp, section);
    }
    if !audio_done {
        anyhow::bail!(
            "{}",
            audio_problem.unwrap_or_else(|| "the offer has no audio".to_string())
        );
    }
    Ok(sdp)
}

/// Get the local IP address (best effort — falls back to 127.0.0.1).
pub fn get_local_ip() -> String {
    // Try to determine local IP by connecting a UDP socket to a public address.
    // This doesn't send any data, just lets the OS pick the outbound interface.
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0")
        && socket.connect("8.8.8.8:80").is_ok()
        && let Ok(addr) = socket.local_addr()
    {
        return addr.ip().to_string();
    }
    "127.0.0.1".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_video_m_line_follows_audio_and_offers_no_video() {
        let offer = generate_sdp_offer("10.0.0.1", 5000, "u", "p", &[], None).sdp;
        let sdp = with_refused_video(&offer);
        assert!(sdp.starts_with(&offer));
        assert!(sdp.contains("\r\nm=video 0 RTP/SAVP 107\r\na=rtpmap:107 H264/90000\r\n"));
        assert!(!accepts_video(&sdp));
        let info = parse_sdp_offer(&sdp).expect("parses");
        assert!(info.video.is_none_or(|v| v.port == 0));
    }

    #[test]
    fn test_parse_sdp_offer_basic() {
        let sdp = "\
v=0\r\n\
o=- 0 0 IN IP4 10.0.0.1\r\n\
s=session\r\n\
c=IN IP4 10.0.0.1\r\n\
t=0 0\r\n\
m=audio 21730 RTP/SAVP 0 8\r\n\
a=ice-ufrag:d3sA\r\n\
a=ice-pwd:somepassword\r\n\
a=candidate:1 1 UDP 2130706431 10.0.0.1 21730 typ host\r\n\
a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:somekey|2^31|1:1\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n";

        let info = parse_sdp_offer(sdp).unwrap();
        assert_eq!(info.ice_ufrag, "d3sA");
        assert_eq!(info.ice_pwd, "somepassword");
        assert_eq!(info.candidate_ip, "10.0.0.1");
        assert_eq!(info.candidate_port, 21730);
        assert!(info.crypto_line.contains("AES_CM_128_HMAC_SHA1_80"));
    }

    #[test]
    fn test_generate_sdp_answer() {
        let offer = SdpOfferInfo {
            ice_ufrag: "abcd".into(),
            ice_pwd: "password".into(),
            crypto_line: "a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:key|2^31".into(),
            crypto_lines: vec!["a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:key|2^31".into()],
            candidate_ip: "10.0.0.1".into(),
            candidate_port: 21730,
            video: None,
        };
        let answer = generate_sdp_answer("192.168.1.100", &offer);
        assert!(answer.contains("v=0"));
        assert!(answer.contains("m=audio"));
        assert!(answer.contains("PCMU/8000"));
        assert!(answer.contains("a=ice-ufrag:"));
        assert!(answer.contains("a=crypto:"));
    }

    #[test]
    fn test_generate_av_sdp_offer() {
        let result = generate_av_sdp_offer(&AvSdpParams {
            local_ip: "192.168.1.100",
            audio_port: 20000,
            video_port: 20002,
            audio_ufrag: "auFr",
            audio_pwd: "audioPassword123456789==",
            video_ufrag: "viFr",
            video_pwd: "videoPassword123456789==",
            audio_candidates: &[],
            video_candidates: &[],
            video_ssrc_base: 1000,
            audio_ssrc: 5555,
            dtls: None,
        });

        let sdp = &result.sdp;

        // Both m-lines present
        assert!(
            sdp.contains("m=audio 20000 RTP/SAVP 0"),
            "missing audio m-line"
        );
        assert!(
            sdp.contains("m=video 20002 RTP/SAVP 122 121 123"),
            "missing video m-line"
        );

        // Session-level attributes
        assert!(sdp.contains("b=CT:99980"), "missing b=CT:99980");
        assert!(
            sdp.contains("a=x-mediabw:main-video send=12000;recv=12000"),
            "missing mediabw"
        );

        // Audio attributes
        assert!(sdp.contains("a=rtpmap:0 PCMU/8000"), "missing PCMU rtpmap");
        assert!(sdp.contains("a=ptime:20"), "missing ptime");
        assert!(
            sdp.contains("a=x-ssrc-range:5555-5555"),
            "missing audio x-ssrc-range"
        );
        assert!(
            sdp.contains("a=rtcp-fb:* x-message app send:dsh recv:dsh"),
            "missing audio rtcp-fb"
        );

        // Video attributes — X-H264UC
        assert!(
            sdp.contains("a=rtpmap:122 X-H264UC/90000"),
            "missing X-H264UC rtpmap"
        );
        assert!(
            sdp.contains("packetization-mode=1;mst-mode=NI-TC"),
            "missing X-H264UC fmtp"
        );
        assert!(
            sdp.contains("a=x-ssrc-range:1000-1099"),
            "missing video x-ssrc-range"
        );
        assert!(sdp.contains("a=x-caps:121"), "missing x-caps for PT 121");

        // MID attributes
        let audio_idx = sdp.find("m=audio").unwrap();
        let video_idx = sdp.find("m=video").unwrap();
        let audio_section = &sdp[audio_idx..video_idx];
        let video_section = &sdp[video_idx..];
        assert!(audio_section.contains("a=mid:0"), "audio missing mid");
        assert!(video_section.contains("a=mid:1"), "video missing mid");

        // Separate ICE credentials
        assert!(sdp.contains("a=ice-ufrag:auFr"), "missing audio ufrag");
        assert!(sdp.contains("a=ice-ufrag:viFr"), "missing video ufrag");
        assert!(
            sdp.contains("a=ice-pwd:audioPassword123456789=="),
            "missing audio pwd"
        );
        assert!(
            sdp.contains("a=ice-pwd:videoPassword123456789=="),
            "missing video pwd"
        );

        // Separate crypto lines (different keys)
        assert_ne!(
            result.audio_crypto_line, result.video_crypto_line,
            "audio and video should have different SRTP keys"
        );

        // Crypto lines in correct sections
        assert!(
            audio_section.contains(&result.audio_crypto_line),
            "audio crypto not in audio section"
        );
        assert!(
            video_section.contains(&result.video_crypto_line),
            "video crypto not in video section"
        );

        // rtcp-mux on both
        assert!(
            audio_section.contains("a=rtcp-mux"),
            "audio missing rtcp-mux"
        );
        assert!(
            video_section.contains("a=rtcp-mux"),
            "video missing rtcp-mux"
        );

        // Labels
        assert!(audio_section.contains("a=label:main-audio"));
        assert!(video_section.contains("a=label:main-video"));

        // Session-level bandwidth hint
        assert!(sdp.contains("a=x-mediabw:main-video send=12000;recv=12000"));

        // Result struct fields
        assert_eq!(result.audio_ufrag, "auFr");
        assert_eq!(result.video_ufrag, "viFr");
    }

    #[test]
    fn test_generate_av_sdp_answer_fresh_credentials() {
        let r1 = generate_av_sdp_answer("10.0.0.1", 30000, 30002, &[], &[]);
        let r2 = generate_av_sdp_answer("10.0.0.1", 30000, 30002, &[], &[]);

        // Each call should produce different credentials
        assert_ne!(
            r1.audio_ufrag, r2.audio_ufrag,
            "ufrags should differ between calls"
        );
        assert_ne!(
            r1.audio_crypto_line, r2.audio_crypto_line,
            "crypto should differ"
        );

        // Audio and video within same result should differ
        assert_ne!(
            r1.audio_ufrag, r1.video_ufrag,
            "audio/video ufrag should differ"
        );
        assert_ne!(
            r1.audio_crypto_line, r1.video_crypto_line,
            "audio/video crypto should differ"
        );
    }

    #[test]
    fn test_parse_av_sdp_roundtrip() {
        let offer = generate_av_sdp_offer(&AvSdpParams {
            local_ip: "10.0.0.5",
            audio_port: 40000,
            video_port: 40002,
            audio_ufrag: "aUfr",
            audio_pwd: "aPwd1234567890123456==",
            video_ufrag: "vUfr",
            video_pwd: "vPwd1234567890123456==",
            audio_candidates: &[],
            video_candidates: &[],
            video_ssrc_base: 5000,
            audio_ssrc: 9999,
            dtls: None,
        });

        let parsed = parse_sdp_offer(&offer.sdp).unwrap();

        // Audio section parsed correctly
        assert_eq!(parsed.ice_ufrag, "aUfr");
        assert_eq!(parsed.ice_pwd, "aPwd1234567890123456==");
        assert_eq!(parsed.candidate_ip, "10.0.0.5");
        assert_eq!(parsed.candidate_port, 40000);
        assert!(!parsed.crypto_lines.is_empty());

        // Video section parsed correctly
        let video = parsed.video.expect("should have video section");
        assert_eq!(video.ice_ufrag, "vUfr");
        assert_eq!(video.ice_pwd, "vPwd1234567890123456==");
        assert_eq!(video.candidate_ip, "10.0.0.5");
        assert_eq!(video.candidate_port, 40002);
        assert!(!video.crypto_lines.is_empty());

        // Video crypto differs from audio crypto
        assert_ne!(parsed.crypto_lines[0], video.crypto_lines[0]);
        assert_eq!(
            video.h264,
            Some(super::super::video::H264Format {
                payload_type: 122,
                microsoft_svc: true,
            })
        );
    }

    #[test]
    fn the_video_m_lines_port_tells_a_refused_video() {
        let live = "a=ice-ufrag:a\r\nm=audio 1 RTP/SAVP 0\r\nm=video 5002 RTP/SAVP 96\r\n";
        let refused = "a=ice-ufrag:a\r\nm=audio 1 RTP/SAVP 0\r\nm=video 0 RTP/SAVP 96\r\n";
        let port = |sdp: &str| parse_sdp_offer(sdp).expect("parses").video.map(|v| v.port);
        assert_eq!(port(live), Some(5002));
        assert_eq!(port(refused), Some(0));
    }

    #[test]
    fn video_answer_picks_the_first_h264_format_in_m_line_order() {
        let answer = "v=0\r\na=ice-ufrag:a\r\nm=audio 1 RTP/SAVP 0\r\n\
            m=video 2 RTP/SAVP 34 97 96\r\na=rtpmap:34 H263/90000\r\n\
            a=rtpmap:96 H264/90000\r\na=rtpmap:97 h264/90000\r\n";
        let video = parse_sdp_offer(answer)
            .expect("parses")
            .video
            .expect("video");
        assert_eq!(
            video.h264,
            Some(super::super::video::H264Format {
                payload_type: 97,
                microsoft_svc: false,
            })
        );
        let no_h264 = "a=ice-ufrag:a\r\nm=video 2 RTP/SAVP 34\r\na=rtpmap:34 H263/90000\r\n";
        let video = parse_sdp_offer(no_h264)
            .expect("parses")
            .video
            .expect("video");
        assert_eq!(video.h264, None);
        let audio_only = generate_sdp_offer("10.0.0.1", 1, "u", "p", &[], None).sdp;
        assert!(!audio_only.contains("m=video"));
    }

    const KEY_A: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwd";
    const KEY_B: &str = "HRwbGhkYFxYVFBMSERAPDg0MCwoJCAcGBQQDAgEA";

    fn web_offer(audio_extra: &str) -> String {
        format!(
            "v=0\r\no=- 1 0 IN IP4 10.0.0.9\r\ns=session\r\nc=IN IP4 10.0.0.9\r\nt=0 0\r\n\
a=group:BUNDLE audio_0 video_1 data_2\r\n\
m=audio 3480 RTP/SAVP 102 9 0 8 13 101\r\na=mid:audio_0\r\na=ice-ufrag:ru\r\na=ice-pwd:rpwd\r\n\
a=rtpmap:102 opus/48000/2\r\na=rtpmap:0 PCMU/8000\r\n{audio_extra}\
a=candidate:1 1 UDP 2130706431 10.0.0.9 3480 typ host\r\n\
m=video 3480 RTP/SAVP 107 99\r\na=mid:video_1\r\na=rtpmap:107 H264/90000\r\na=rtpmap:99 rtx/90000\r\n\
a=crypto:5 AES_CM_128_HMAC_SHA1_80 inline:{KEY_B}|2^31\r\n\
m=x-data 3480 RTP/SAVP 127 126\r\na=mid:data_2\r\n"
        )
    }

    fn sdes(tag: u32, key: &str, mki: &str) -> String {
        format!("a=crypto:{tag} AES_CM_128_HMAC_SHA1_80 inline:{key}|2^31{mki}\r\n")
    }

    fn local<'a>(port: u16, crypto: &'a str) -> LocalMedia<'a> {
        LocalMedia {
            port,
            ufrag: "ours",
            pwd: "ourpassword",
            crypto_line: Some(crypto),
            dtls: None,
            candidates: &[],
            ssrc: Some(42),
        }
    }

    fn m_lines(sdp: &str) -> Vec<&str> {
        sdp.lines().filter(|l| l.starts_with("m=")).collect()
    }

    #[test]
    fn an_answer_keeps_every_offered_m_line_and_refuses_what_it_cannot_carry() {
        let crypto = generate_crypto_line();
        let answer = generate_sdp_answer_to(
            &web_offer(&sdes(3, KEY_A, "")),
            &AnswerParams {
                local_ip: "192.168.1.2",
                audio: local(5000, &crypto),
                video: None,
            },
        )
        .expect("answer");
        assert_eq!(
            m_lines(&answer),
            [
                "m=audio 5000 RTP/SAVP 0",
                "m=video 0 RTP/SAVP 107 99",
                "m=x-data 0 RTP/SAVP 127 126"
            ]
        );
        assert!(answer.contains("a=mid:audio_0\r\n"));
        assert!(answer.contains("a=mid:data_2\r\n"));
        let retagged = crypto.replacen("a=crypto:2 ", "a=crypto:3 ", 1);
        assert!(answer.contains(&format!("{retagged}\r\n")));
        assert!(answer.contains("a=sendrecv\r\n"));
        assert!(!accepts_video(&answer));
        assert!(answer.contains("a=ice-ufrag:ours\r\n"));
        assert!(answer.contains("a=candidate:1 1 UDP 2130706431 192.168.1.2 5000 typ host"));
        assert!(!answer.contains("BUNDLE"));
        let info = parse_sdp_offer(&answer).expect("parses back");
        assert_eq!(info.ice_ufrag, "ours");
        assert_eq!(info.crypto_lines, [retagged]);
    }

    #[test]
    fn an_answer_takes_offered_h264_video_only_when_asked() {
        let (audio, video) = (generate_crypto_line(), generate_crypto_line());
        let answer = generate_sdp_answer_to(
            &web_offer(&sdes(3, KEY_A, "")),
            &AnswerParams {
                local_ip: "192.168.1.2",
                audio: local(5000, &audio),
                video: Some(local(5002, &video)),
            },
        )
        .expect("answer");
        assert!(accepts_video(&answer));
        assert_eq!(m_lines(&answer)[1], "m=video 5002 RTP/SAVP 107");
        assert!(answer.contains("a=rtpmap:107 H264/90000\r\n"));
        assert!(answer.contains("a=x-ssrc-range:42-141\r\n"));
        let info = parse_sdp_offer(&answer).expect("parses back");
        let video_info = info.video.expect("video");
        assert_eq!(
            video_info.crypto_lines,
            [video.replacen("a=crypto:2 ", "a=crypto:5 ", 1)]
        );
        assert_eq!(video_info.h264.map(|f| f.payload_type), Some(107));
    }

    #[test]
    fn an_offer_without_pcmu_audio_cannot_be_answered() {
        let crypto = generate_crypto_line();
        let params = AnswerParams {
            local_ip: "192.168.1.2",
            audio: local(5000, &crypto),
            video: None,
        };
        let opus_only = "v=0\r\nm=audio 1 RTP/SAVP 102\r\na=rtpmap:102 opus/48000/2\r\n";
        assert!(generate_sdp_answer_to(opus_only, &params).is_err());
        let no_audio = "v=0\r\nm=video 1 RTP/SAVP 107\r\n";
        assert!(generate_sdp_answer_to(no_audio, &params).is_err());
    }

    fn answer_for(audio_extra: &str) -> Result<String> {
        let crypto = generate_crypto_line();
        generate_sdp_answer_to(
            &web_offer(audio_extra),
            &AnswerParams {
                local_ip: "192.168.1.2",
                audio: local(5000, &crypto),
                video: None,
            },
        )
    }

    #[test]
    fn a_dtls_only_offer_is_refused_by_an_answerer_without_dtls() {
        let dtls = "a=fingerprint:sha-256 AA:BB\r\na=setup:actpass\r\n";
        let error = answer_for(dtls).expect_err("refused").to_string();
        assert!(error.contains("SDES"), "{error}");
    }

    fn their_fingerprint() -> Fingerprint {
        Fingerprint::parse(&format!("sha-256 {}", ["AB"; 32].join(":"))).expect("parses")
    }

    fn dtls_lines(fingerprint: &Fingerprint, setup: &str) -> String {
        format!(
            "a=fingerprint:{}\r\na=setup:{setup}\r\n",
            fingerprint.sdp_value()
        )
    }

    /// The web offer with DTLS on every m-line and no SDES key, as Teams
    /// sends it.
    fn dtls_web_offer(setup: &str) -> String {
        let lines = dtls_lines(&their_fingerprint(), setup);
        web_offer(&lines)
            .replace(&sdes(5, KEY_B, ""), &lines)
            .replace("a=mid:data_2\r\n", &format!("a=mid:data_2\r\n{lines}"))
    }

    fn dtls_answer(offer: &str, role: Option<DtlsRole>, crypto: Option<&str>) -> Result<String> {
        let ours = Fingerprint::parse(&format!("sha-256 {}", ["CD"; 32].join(":")))?;
        let media = |port| LocalMedia {
            crypto_line: crypto,
            dtls: Some(LocalDtls {
                fingerprint: &ours,
                role,
            }),
            ..local(port, "")
        };
        generate_sdp_answer_to(
            offer,
            &AnswerParams {
                local_ip: "192.168.1.2",
                audio: media(5000),
                video: Some(media(5002)),
            },
        )
    }

    #[test]
    fn a_dtls_only_offer_is_answered_with_our_fingerprint_and_the_role_it_leaves_us() {
        let answer = dtls_answer(&dtls_web_offer("passive"), None, None).expect("answer");
        assert_eq!(
            m_lines(&answer),
            [
                "m=audio 5000 RTP/SAVP 0",
                "m=video 5002 RTP/SAVP 107",
                "m=x-data 0 RTP/SAVP 127 126"
            ]
        );
        let ours = format!("a=fingerprint:sha-256 {}\r\n", ["CD"; 32].join(":"));
        assert_eq!(answer.matches(&ours).count(), 2, "audio and video");
        assert_eq!(answer.matches("a=setup:active\r\n").count(), 2);
        assert!(!answer.contains("a=crypto"));
        let back = offered_keys(&answer, "audio", None, Exchange::Answer).expect("audio");
        assert_eq!(back.setup, Some(Setup::Active));
        assert!(back.crypto.is_none() && back.fingerprint.is_some());

        let answer = dtls_answer(&dtls_web_offer("active"), None, None).expect("answer");
        assert!(answer.contains("a=setup:passive\r\n"));
    }

    #[test]
    fn an_offer_that_leaves_the_role_open_keeps_the_running_association_role() {
        let fresh = dtls_answer(&dtls_web_offer("actpass"), None, None).expect("answer");
        assert!(fresh.contains("a=setup:active\r\n"));
        let running =
            dtls_answer(&dtls_web_offer("actpass"), Some(DtlsRole::Server), None).expect("answer");
        assert!(running.contains("a=setup:passive\r\n"));
        assert!(!running.contains("a=setup:active"));
    }

    #[test]
    fn an_offer_with_both_keys_is_answered_with_sdes() {
        let crypto = generate_crypto_line();
        let both = format!(
            "{}{}",
            sdes(3, KEY_A, ""),
            dtls_lines(&their_fingerprint(), "actpass")
        );
        let answer = dtls_answer(&web_offer(&both), None, Some(&crypto)).expect("answer");
        let audio = answer.split("m=video").next().unwrap_or_default();
        assert!(audio.contains("a=crypto:3 AES_CM_128_HMAC_SHA1_80 inline:"));
        assert!(!audio.contains("a=fingerprint") && !audio.contains("a=setup"));
    }

    #[test]
    fn an_offer_whose_fingerprint_snak_cannot_check_is_refused() {
        let sha1 = "a=fingerprint:sha-1 AA:BB:CC\r\na=setup:actpass\r\n";
        let error = dtls_answer(&web_offer(sha1), None, None)
            .expect_err("refused")
            .to_string();
        assert!(error.contains("fingerprint"), "{error}");
        let holdconn = dtls_lines(&their_fingerprint(), "holdconn");
        assert!(dtls_answer(&web_offer(&holdconn), None, None).is_err());
    }

    #[test]
    fn an_accepted_m_line_mirrors_a_udp_srtp_protocol_and_answers_tcp_with_rtp_savp() {
        let webrtc = dtls_web_offer("actpass").replacen(
            "m=audio 3480 RTP/SAVP",
            "m=audio 3480 UDP/TLS/RTP/SAVPF",
            1,
        );
        let answer = dtls_answer(&webrtc, None, None).expect("answer");
        assert_eq!(m_lines(&answer)[0], "m=audio 5000 UDP/TLS/RTP/SAVPF 0");
        let tcp = dtls_web_offer("passive").replacen(
            "m=audio 3480 RTP/SAVP",
            "m=audio 3480 TCP/RTP/SAVP",
            1,
        );
        let answer = dtls_answer(&tcp, None, None).expect("answer");
        assert_eq!(m_lines(&answer)[0], "m=audio 5000 RTP/SAVP 0");
    }

    #[test]
    fn fingerprint_and_setup_are_read_per_m_line_with_the_session_as_fallback() {
        let offer = format!(
            "v=0\r\n{}m=audio 1 RTP/SAVP 0\r\na=ice-ufrag:a\r\na=setup:passive\r\n\
             m=video 2 RTP/SAVP 96\r\na=rtpmap:96 H264/90000\r\n",
            dtls_lines(&their_fingerprint(), "actpass")
        );
        let audio = offered_keys(&offer, "audio", None, Exchange::Offer).expect("audio");
        assert_eq!(audio.setup, Some(Setup::Passive));
        assert_eq!(audio.fingerprint, Some(their_fingerprint()));
        let video = offered_keys(&offer, "video", None, Exchange::Offer).expect("video");
        assert_eq!(video.setup, Some(Setup::Actpass));
        assert_eq!(video.fingerprint, Some(their_fingerprint()));
    }

    #[test]
    fn of_several_fingerprints_the_first_sha256_counts_for_the_answer_and_for_media() {
        let first = their_fingerprint();
        let second =
            Fingerprint::parse(&format!("sha-256 {}", ["EF"; 32].join(":"))).expect("parses");
        let lines = format!(
            "a=fingerprint:sha-1 AA:BB:CC\r\na=fingerprint:{}\r\na=fingerprint:{}\r\n\
             a=setup:passive\r\n",
            first.sdp_value(),
            second.sdp_value()
        );
        let offer = web_offer(&lines);
        assert_eq!(
            offered_keys(&offer, "audio", None, Exchange::Offer).and_then(|k| k.fingerprint),
            Some(first)
        );
        assert!(dtls_answer(&offer, None, None).is_ok());
    }

    #[test]
    fn a_running_stream_answers_only_in_its_own_kind_of_keys() {
        let crypto = generate_crypto_line();
        let both = format!(
            "{}{}",
            sdes(3, KEY_A, ""),
            dtls_lines(&their_fingerprint(), "passive")
        );
        let dtls_kept = dtls_answer(&web_offer(&both), Some(DtlsRole::Client), None)
            .expect("a DTLS stream answers a both-keys offer with DTLS");
        let audio = dtls_kept.split("m=video").next().unwrap_or_default();
        assert!(audio.contains("a=setup:active") && !audio.contains("a=crypto"));
        let sdes_only = generate_sdp_answer_to(
            &dtls_web_offer("passive"),
            &AnswerParams {
                local_ip: "192.168.1.2",
                audio: local(5000, &crypto),
                video: None,
            },
        );
        assert!(sdes_only.is_err(), "an SDES stream can't answer DTLS only");
    }

    #[test]
    fn the_answer_and_media_keying_pick_the_same_m_line_when_the_first_has_no_usable_keys() {
        let offer = format!(
            "v=0\r\nm=audio 4000 RTP/SAVP 0\r\na=mid:a\r\na=fingerprint:sha-1 AA:BB\r\n\
             a=setup:passive\r\nm=audio 4002 RTP/SAVP 0\r\na=mid:b\r\n{}",
            dtls_lines(&their_fingerprint(), "passive")
        );
        let answer = dtls_answer(&offer, None, None).expect("answer");
        let lines = m_lines(&answer);
        assert!(lines[0].starts_with("m=audio 0 "), "{lines:?}");
        assert!(lines[1].starts_with("m=audio 5000 "), "{lines:?}");
        let keys = offered_keys(&offer, "audio", None, Exchange::Offer).expect("usable audio");
        assert_eq!(keys.fingerprint, Some(their_fingerprint()));
        assert!(offered_keys(&offer, "audio", Some(KeyKind::Sdes), Exchange::Offer).is_none());
    }

    #[test]
    fn an_answer_that_says_actpass_gives_no_dtls_keys_so_reading_falls_through() {
        let offer = format!(
            "v=0\r\nm=audio 4000 RTP/SAVP 0\r\n{}m=audio 4002 RTP/SAVP 0\r\n{}",
            dtls_lines(&their_fingerprint(), "actpass"),
            dtls_lines(&their_fingerprint(), "active")
        );
        let as_answer = offered_keys(&offer, "audio", None, Exchange::Answer).expect("second");
        assert_eq!(as_answer.setup, Some(Setup::Active));
        let as_offer = offered_keys(&offer, "audio", None, Exchange::Offer).expect("first");
        assert_eq!(as_offer.setup, Some(Setup::Actpass));
    }

    #[test]
    fn an_offer_without_setup_is_active_so_we_answer_passive() {
        let fingerprint = format!("a=fingerprint:{}\r\n", their_fingerprint().sdp_value());
        let answer = dtls_answer(&web_offer(&fingerprint), None, None).expect("answer");
        let audio = answer.split("m=video").next().unwrap_or_default();
        assert!(audio.contains("a=setup:passive\r\n"), "{audio}");
    }

    #[test]
    fn our_offers_carry_an_sdes_key_and_our_fingerprint() {
        let ours = their_fingerprint();
        let dtls = Some(OfferDtls {
            fingerprint: &ours,
            setup: Setup::Actpass,
        });
        let audio = generate_sdp_offer("10.0.0.1", 1, "u", "p", &[], dtls).sdp;
        assert!(audio.contains("a=crypto:2 "));
        assert!(audio.contains(&format!("a=fingerprint:{}\r\n", ours.sdp_value())));
        assert!(audio.contains("a=setup:actpass\r\n"));
        let av = generate_av_sdp_offer(&AvSdpParams {
            local_ip: "10.0.0.5",
            audio_port: 40000,
            video_port: 40002,
            audio_ufrag: "aUfr",
            audio_pwd: "aPwd1234567890123456==",
            video_ufrag: "vUfr",
            video_pwd: "vPwd1234567890123456==",
            audio_candidates: &[],
            video_candidates: &[],
            video_ssrc_base: 5000,
            audio_ssrc: 9999,
            dtls: Some(OfferDtls {
                fingerprint: &ours,
                setup: Setup::Active,
            }),
        })
        .sdp;
        assert_eq!(av.matches("a=setup:active\r\n").count(), 2);
        assert_eq!(av.matches("a=crypto:").count(), 2);
        assert!(
            !generate_sdp_offer("10.0.0.1", 1, "u", "p", &[], None)
                .sdp
                .contains("a=setup")
        );
    }

    #[test]
    fn the_answer_mirrors_the_offered_direction() {
        for (offered, answered) in [
            ("sendonly", "recvonly"),
            ("recvonly", "sendonly"),
            ("inactive", "inactive"),
            ("sendrecv", "sendrecv"),
        ] {
            let extra = format!("a={offered}\r\n{}", sdes(1, KEY_A, ""));
            let answer = answer_for(&extra).expect("answer");
            let audio = answer.split("m=video").next().unwrap_or_default();
            assert!(audio.contains(&format!("a={answered}\r\n")), "{offered}");
        }
    }

    #[test]
    fn turned_off_audio_is_refused() {
        let offer = format!("v=0\r\nm=audio 0 RTP/SAVP 0\r\n{}", sdes(1, KEY_A, ""));
        let crypto = generate_crypto_line();
        let params = AnswerParams {
            local_ip: "192.168.1.2",
            audio: local(5000, &crypto),
            video: None,
        };
        let error = generate_sdp_answer_to(&offer, &params)
            .expect_err("refused")
            .to_string();
        assert!(error.contains("turned off"), "{error}");
    }

    #[test]
    fn a_key_without_mki_is_preferred_and_its_tag_answered() {
        let lines = vec![
            sdes(1, KEY_A, "|1:1").trim_end().to_string(),
            "a=crypto:2 AES_CM_128_HMAC_SHA1_32 inline:abc|2^31".to_string(),
            sdes(4, KEY_B, "").trim_end().to_string(),
        ];
        let chosen = select_crypto(&lines).expect("usable");
        assert!(chosen.starts_with("a=crypto:4 "));
        let only_mki = vec![lines[0].clone()];
        assert_eq!(select_crypto(&only_mki), Some(lines[0].as_str()));
        assert!(select_crypto(&[lines[1].clone()]).is_none());

        let extra = format!("{}{}", sdes(1, KEY_A, "|1:1"), sdes(4, KEY_B, ""));
        let answer = answer_for(&extra).expect("answer");
        assert!(answer.contains("a=crypto:4 AES_CM_128_HMAC_SHA1_80 inline:"));
        assert!(!answer.contains("|1:1"));
    }
}
