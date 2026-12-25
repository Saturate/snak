// Ported from ost (https://github.com/eisbaw/ost, src/calling/video.rs at 0892144),
// MIT licensed; ost's notice is in LICENSE-ost next to this crate's Cargo.toml.

//! H.264 over RTP (RFC 6184), with Microsoft's X-H264UC wrapping (MS-H264PF)
//! that Teams expects: a PACSI NAL unit opens each access unit and a prefix
//! NAL unit precedes each coded slice. No codec lives here; frames come in
//! and go out as NAL units.

use anyhow::{Result, bail};

use crate::rtp;

/// Payload type Teams and ost use for X-H264UC.
pub const PT_H264: u8 = 122;

/// RTP clock for video.
pub const CLOCK_RATE: u32 = 90_000;

/// Largest RTP payload the packetizer emits before fragmenting.
pub const DEFAULT_MTU: usize = 1200;

/// The PACSI NAL unit must fit one packet, so a smaller MTU is refused.
pub const MIN_MTU: usize = 128;

/// X-H264UC reserves 100 SSRCs for temporal and spatial layers.
pub const VIDEO_SSRC_RANGE_SIZE: u32 = 100;

/// A reassembled access unit larger than this is dropped, so a hostile
/// sender can't make us buffer without bound.
pub const MAX_ACCESS_UNIT_BYTES: usize = 4 * 1024 * 1024;

/// Same bound, on the number of NAL units in one access unit.
pub const MAX_NALS_PER_ACCESS_UNIT: usize = 1024;

const NAL_TYPE_MASK: u8 = 0x1F;
const NAL_NRI_MASK: u8 = 0x60;
const NAL_FORBIDDEN_BIT: u8 = 0x80;
const NAL_TYPE_SLICE: u8 = 1;
const NAL_TYPE_IDR: u8 = 5;
const NAL_TYPE_SEI: u8 = 6;
const NAL_TYPE_SPS: u8 = 7;
const NAL_TYPE_PPS: u8 = 8;
const NAL_TYPE_PREFIX: u8 = 14;
const NAL_TYPE_STAP_A: u8 = 24;
const NAL_TYPE_FU_A: u8 = 28;
const NAL_TYPE_PACSI: u8 = 30;
const FU_START_BIT: u8 = 0x80;
const FU_END_BIT: u8 = 0x40;
const FU_HEADER_LEN: usize = 2;
const STAP_A_SIZE_LEN: usize = 2;
const RTP_MARKER_BIT: u8 = 0x80;
const RTP_PADDING_BIT: u8 = 0x20;

const STREAM_LAYOUT_UUID: [u8; 16] = [
    0x13, 0x9F, 0xB1, 0xA9, 0x44, 0x6A, 0x4D, 0xEC, 0x8C, 0xBF, 0x65, 0xB1, 0xE1, 0x2D, 0x2C, 0xFD,
];
const BITSTREAM_INFO_UUID: [u8; 16] = [
    0x05, 0xFB, 0xC6, 0xB9, 0x5A, 0x80, 0x40, 0xE5, 0xA2, 0x2A, 0xAB, 0x40, 0x20, 0x26, 0x7E, 0x26,
];
const SEI_USER_DATA_UNREGISTERED: u8 = 5;

/// 90 kHz RTP timestamps from a monotonic clock, starting at a random
/// offset as RFC 3550 asks.
#[derive(Debug, Clone, Copy)]
pub struct VideoClock {
    start: std::time::Instant,
    offset: u32,
}

impl VideoClock {
    pub fn new() -> Result<Self> {
        let mut offset = [0u8; 4];
        getrandom::fill(&mut offset)
            .map_err(|e| anyhow::anyhow!("no randomness for the video clock: {e}"))?;
        Ok(Self {
            start: std::time::Instant::now(),
            offset: u32::from_be_bytes(offset),
        })
    }

    pub fn now(&self) -> u32 {
        const MICROS_PER_SECOND: u128 = 1_000_000;
        let ticks = self.start.elapsed().as_micros() * u128::from(CLOCK_RATE) / MICROS_PER_SECOND;
        self.offset.wrapping_add(ticks as u32)
    }
}

/// What a NAL unit header says it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalKind {
    Slice,
    Idr,
    Sei,
    Sps,
    Pps,
    Prefix,
    Pacsi,
    StapA,
    FuA,
    Other(u8),
}

impl NalKind {
    pub fn of(header: u8) -> Self {
        match header & NAL_TYPE_MASK {
            NAL_TYPE_SLICE => Self::Slice,
            NAL_TYPE_IDR => Self::Idr,
            NAL_TYPE_SEI => Self::Sei,
            NAL_TYPE_SPS => Self::Sps,
            NAL_TYPE_PPS => Self::Pps,
            NAL_TYPE_PREFIX => Self::Prefix,
            NAL_TYPE_PACSI => Self::Pacsi,
            NAL_TYPE_STAP_A => Self::StapA,
            NAL_TYPE_FU_A => Self::FuA,
            other => Self::Other(other),
        }
    }

    fn is_slice(self) -> bool {
        matches!(self, Self::Slice | Self::Idr)
    }
}

/// How the video payload type wraps H.264: plain RFC 6184, or Teams'
/// X-H264UC with PACSI and prefix NAL units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wrapping {
    Plain,
    MicrosoftSvc(SvcConfig),
}

/// The base layer described in X-H264UC's PACSI Stream Layout SEI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvcConfig {
    pub coded_width: u16,
    pub coded_height: u16,
    pub display_width: u16,
    pub display_height: u16,
    pub bitrate: u32,
    /// 0 = 7.5, 1 = 12.5, 2 = 15, 3 = 25, 4 = 30 frames per second.
    pub fps_idx: u8,
    pub constrained_baseline: bool,
}

impl Default for SvcConfig {
    fn default() -> Self {
        Self {
            coded_width: 320,
            coded_height: 240,
            display_width: 320,
            display_height: 240,
            bitrate: 256_000,
            fps_idx: 2,
            constrained_baseline: true,
        }
    }
}

/// The H.264 payload type a peer's SDP offers for video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H264Format {
    pub payload_type: u8,
    /// `X-H264UC`: wrap with PACSI and prefix NAL units.
    pub microsoft_svc: bool,
}

/// One frame's worth of NAL units, without start codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    /// 90 kHz RTP timestamp.
    pub timestamp: u32,
    pub nals: Vec<Vec<u8>>,
}

impl AccessUnit {
    /// Contains an IDR slice, so a decoder can start here.
    pub fn is_keyframe(&self) -> bool {
        self.nals
            .iter()
            .any(|n| n.first().is_some_and(|&h| NalKind::of(h) == NalKind::Idr))
    }

    /// The NAL units as an Annex B byte stream (4-byte start codes).
    pub fn to_annex_b(&self) -> Vec<u8> {
        to_annex_b(&self.nals)
    }
}

/// Joins NAL units into an Annex B byte stream.
pub fn to_annex_b<N: AsRef<[u8]>>(nals: &[N]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nals.iter().map(|n| n.as_ref().len() + 4).sum());
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal.as_ref());
    }
    out
}

/// Splits an Annex B byte stream at its 3- or 4-byte start codes. Bytes
/// before the first start code are not a NAL unit and are skipped.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (n, &start) in starts.iter().enumerate() {
        let begin = start + 3;
        let mut end = starts.get(n + 1).copied().unwrap_or(data.len());
        while end > begin && data[end - 1] == 0 && starts.get(n + 1).is_some() {
            end -= 1;
        }
        if end > begin {
            nals.push(&data[begin..end]);
        }
    }
    nals
}

/// Turns access units into RTP packets: single NAL unit packets, FU-A for
/// NAL units over the MTU, and the marker bit on the last packet.
#[derive(Debug)]
pub struct Packetizer {
    ssrc: u32,
    payload_type: u8,
    mtu: usize,
    seq: u16,
    wrapping: Wrapping,
    ref_frm_cnt: u8,
}

impl Packetizer {
    pub fn new(ssrc: u32, payload_type: u8, mtu: usize, wrapping: Wrapping) -> Result<Self> {
        if mtu < MIN_MTU {
            bail!("video MTU {mtu} is below {MIN_MTU}");
        }
        if payload_type > 127 {
            bail!("RTP payload type {payload_type} is out of range");
        }
        let mut random = [0u8; 3];
        getrandom::fill(&mut random)
            .map_err(|e| anyhow::anyhow!("no randomness for the video stream: {e}"))?;
        Ok(Self {
            ssrc,
            payload_type,
            mtu,
            seq: u16::from_be_bytes([random[0], random[1]]),
            wrapping,
            ref_frm_cnt: random[2],
        })
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    /// RTP packets, unencrypted, for one access unit. Empty NAL units are
    /// skipped; nothing comes out when none is left.
    pub fn packetize<N: AsRef<[u8]>>(&mut self, nals: &[N], timestamp: u32) -> Vec<Vec<u8>> {
        let nals: Vec<&[u8]> = nals
            .iter()
            .map(AsRef::as_ref)
            .filter(|n| !n.is_empty())
            .collect();
        if nals.is_empty() {
            return Vec::new();
        }
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        let svc = match &self.wrapping {
            Wrapping::MicrosoftSvc(config) => Some(config.clone()),
            Wrapping::Plain => None,
        };
        if let Some(config) = &svc {
            let has_idr = nals.iter().any(|n| NalKind::of(n[0]) == NalKind::Idr);
            let count = u8::try_from(nals.len()).unwrap_or(u8::MAX);
            payloads.push(pacsi_nal(config, self.ref_frm_cnt, count, has_idr));
        }
        for nal in &nals {
            let kind = NalKind::of(nal[0]);
            if svc.is_some() && kind.is_slice() {
                payloads.push(prefix_nal(nal[0], kind == NalKind::Idr).to_vec());
            }
            if nal.len() <= self.mtu {
                payloads.push(nal.to_vec());
            } else {
                payloads.extend(fragment(nal, self.mtu));
            }
        }
        if svc.is_some() && nals.iter().any(|n| n[0] & NAL_NRI_MASK != 0) {
            self.ref_frm_cnt = self.ref_frm_cnt.wrapping_add(1);
        }
        let last = payloads.len() - 1;
        payloads
            .iter()
            .enumerate()
            .map(|(i, payload)| self.rtp_packet(payload, i == last, timestamp))
            .collect()
    }

    fn rtp_packet(&mut self, payload: &[u8], marker: bool, timestamp: u32) -> Vec<u8> {
        let mut packet = rtp::encode(self.payload_type, self.seq, timestamp, self.ssrc, payload);
        if marker {
            packet[1] |= RTP_MARKER_BIT;
        }
        self.seq = self.seq.wrapping_add(1);
        packet
    }
}

fn fragment(nal: &[u8], mtu: usize) -> Vec<Vec<u8>> {
    let header = nal[0];
    let indicator = (header & (NAL_FORBIDDEN_BIT | NAL_NRI_MASK)) | NAL_TYPE_FU_A;
    let kind = header & NAL_TYPE_MASK;
    let body = &nal[1..];
    let chunk = mtu - FU_HEADER_LEN;
    let count = body.len().div_ceil(chunk);
    body.chunks(chunk)
        .enumerate()
        .map(|(i, piece)| {
            let mut fu_header = kind;
            if i == 0 {
                fu_header |= FU_START_BIT;
            }
            if i + 1 == count {
                fu_header |= FU_END_BIT;
            }
            let mut payload = Vec::with_capacity(FU_HEADER_LEN + piece.len());
            payload.push(indicator);
            payload.push(fu_header);
            payload.extend_from_slice(piece);
            payload
        })
        .collect()
}

/// RFC 6190 SVC extension for the base layer: R=1, I=idr, PRID=0; N=1,
/// DID=0, QID=0; TID=0, U=0, D=0, O=1, RR=3.
fn svc_extension(is_idr: bool) -> [u8; 3] {
    [0x80 | if is_idr { 0x40 } else { 0x00 }, 0x80, 0x07]
}

fn prefix_nal(slice_header: u8, is_idr: bool) -> [u8; 4] {
    let ext = svc_extension(is_idr);
    [
        (slice_header & NAL_NRI_MASK) | NAL_TYPE_PREFIX,
        ext[0],
        ext[1],
        ext[2],
    ]
}

fn stream_layout_sei(config: &SvcConfig) -> Vec<u8> {
    const LAYER_DESCRIPTION_LEN: u8 = 16;
    const PAYLOAD_LEN: u8 = 16 + 8 + 1 + 1 + LAYER_DESCRIPTION_LEN;
    let mut sei = Vec::with_capacity(2 + usize::from(PAYLOAD_LEN));
    sei.push(SEI_USER_DATA_UNREGISTERED);
    sei.push(PAYLOAD_LEN);
    sei.extend_from_slice(&STREAM_LAYOUT_UUID);
    sei.extend_from_slice(&[0x01, 0, 0, 0, 0, 0, 0, 0]);
    sei.push(0x01);
    sei.push(LAYER_DESCRIPTION_LEN);
    sei.extend_from_slice(&config.coded_width.to_be_bytes());
    sei.extend_from_slice(&config.coded_height.to_be_bytes());
    sei.extend_from_slice(&config.display_width.to_be_bytes());
    sei.extend_from_slice(&config.display_height.to_be_bytes());
    sei.extend_from_slice(&config.bitrate.to_be_bytes());
    sei.push(config.fps_idx << 3);
    sei.push(if config.constrained_baseline {
        0x02
    } else {
        0x00
    });
    sei.extend_from_slice(&[0, 0]);
    sei
}

fn bitstream_info_sei(ref_frm_cnt: u8, nal_count: u8) -> Vec<u8> {
    const PAYLOAD_LEN: u8 = 16 + 1 + 1;
    let mut sei = Vec::with_capacity(2 + usize::from(PAYLOAD_LEN));
    sei.push(SEI_USER_DATA_UNREGISTERED);
    sei.push(PAYLOAD_LEN);
    sei.extend_from_slice(&BITSTREAM_INFO_UUID);
    sei.push(ref_frm_cnt);
    sei.push(nal_count);
    sei
}

/// MS-H264PF PACSI: NAL type 30, the SVC extension, then an SEI NAL unit
/// carrying the Stream Layout and Bitstream Info messages.
fn pacsi_nal(config: &SvcConfig, ref_frm_cnt: u8, nal_count: u8, has_idr: bool) -> Vec<u8> {
    const PACSI_HEADER: u8 = NAL_NRI_MASK | NAL_TYPE_PACSI;
    let mut pacsi = vec![PACSI_HEADER];
    pacsi.extend_from_slice(&svc_extension(has_idr));
    pacsi.push(NAL_TYPE_SEI);
    pacsi.extend(stream_layout_sei(config));
    pacsi.extend(bitstream_info_sei(ref_frm_cnt, nal_count));
    pacsi
}

/// Counters for one inbound video stream.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DepacketizerStats {
    pub frames: u64,
    /// Access units thrown away: incomplete, malformed, oversized, or not
    /// decodable because the keyframe they depend on was lost.
    pub dropped_frames: u64,
    pub lost_packets: u64,
    pub late_packets: u64,
    pub malformed_packets: u64,
}

/// What one RTP packet produced.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Depacketized {
    /// Complete access units, oldest first; at most two.
    pub frames: Vec<AccessUnit>,
    /// The stream can't be decoded until the sender sends a keyframe: send
    /// a picture loss indication.
    pub keyframe_needed: bool,
}

/// Rebuilds access units from RTP packets: single NAL unit, STAP-A and
/// FU-A payloads, with the marker bit ending each access unit. After any
/// loss it drops frames until the next keyframe and asks for one.
#[derive(Debug)]
pub struct Depacketizer {
    expected_seq: Option<u16>,
    timestamp: Option<u32>,
    nals: Vec<Vec<u8>>,
    bytes: usize,
    fu: Option<Vec<u8>>,
    broken: bool,
    awaiting_keyframe: bool,
    stats: DepacketizerStats,
}

impl Default for Depacketizer {
    fn default() -> Self {
        Self {
            expected_seq: None,
            timestamp: None,
            nals: Vec::new(),
            bytes: 0,
            fu: None,
            broken: false,
            awaiting_keyframe: true,
            stats: DepacketizerStats::default(),
        }
    }
}

impl Depacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> DepacketizerStats {
        self.stats
    }

    /// Takes one decrypted RTP packet. Malformed packets never panic; they
    /// count as loss.
    pub fn push_packet(&mut self, packet: &[u8]) -> Depacketized {
        match rtp_parts(packet) {
            Some((seq, timestamp, marker, payload)) => self.push(seq, timestamp, marker, payload),
            None => {
                self.stats.malformed_packets += 1;
                let mut out = Depacketized::default();
                self.lose(&mut out);
                out
            }
        }
    }

    /// Takes one RTP payload with its header fields.
    pub fn push(&mut self, seq: u16, timestamp: u32, marker: bool, payload: &[u8]) -> Depacketized {
        let mut out = Depacketized::default();
        if let Some(expected) = self.expected_seq {
            let delta = seq.wrapping_sub(expected) as i16;
            if delta < 0 {
                self.stats.late_packets += 1;
                return out;
            }
            if delta > 0 {
                self.stats.lost_packets += delta.unsigned_abs() as u64;
                self.lose(&mut out);
            }
        }
        self.expected_seq = Some(seq.wrapping_add(1));

        if self.timestamp.is_some_and(|t| t != timestamp) {
            self.finish(&mut out);
        }
        self.timestamp = Some(timestamp);

        if !self.take_payload(payload) {
            self.stats.malformed_packets += 1;
            self.lose(&mut out);
        }
        if marker {
            self.finish(&mut out);
        }
        out
    }

    fn lose(&mut self, out: &mut Depacketized) {
        self.broken = true;
        self.awaiting_keyframe = true;
        self.fu = None;
        out.keyframe_needed = true;
    }

    fn take_payload(&mut self, payload: &[u8]) -> bool {
        let Some(&header) = payload.first() else {
            return false;
        };
        if header & NAL_FORBIDDEN_BIT != 0 {
            return false;
        }
        match NalKind::of(header) {
            NalKind::StapA => self.take_stap_a(&payload[1..]),
            NalKind::FuA => self.take_fu_a(payload),
            NalKind::Other(0 | 25..=27 | 29 | 31) => false,
            _ => self.add_nal(payload.to_vec()),
        }
    }

    fn take_stap_a(&mut self, mut rest: &[u8]) -> bool {
        if rest.is_empty() {
            return false;
        }
        while !rest.is_empty() {
            let Some((size, tail)) = rest.split_first_chunk::<STAP_A_SIZE_LEN>() else {
                return false;
            };
            let size = usize::from(u16::from_be_bytes(*size));
            if size == 0 || size > tail.len() {
                return false;
            }
            let (nal, tail) = tail.split_at(size);
            if nal[0] & NAL_FORBIDDEN_BIT != 0 || !self.add_nal(nal.to_vec()) {
                return false;
            }
            rest = tail;
        }
        true
    }

    fn take_fu_a(&mut self, payload: &[u8]) -> bool {
        let [indicator, fu_header, body @ ..] = payload else {
            return false;
        };
        let kind = fu_header & NAL_TYPE_MASK;
        if !(1..=23).contains(&kind) {
            return false;
        }
        let start = fu_header & FU_START_BIT != 0;
        let end = fu_header & FU_END_BIT != 0;
        if start && end {
            return false;
        }
        if start {
            if self.fu.is_some() {
                return false;
            }
            let header = (indicator & (NAL_FORBIDDEN_BIT | NAL_NRI_MASK)) | kind;
            let mut nal = Vec::with_capacity(1 + body.len());
            nal.push(header);
            nal.extend_from_slice(body);
            if !self.within_limits(nal.len()) {
                return false;
            }
            self.fu = Some(nal);
            return true;
        }
        let Some(mut nal) = self.fu.take() else {
            return false;
        };
        if NalKind::of(nal[0]) != NalKind::of(kind) || !self.within_limits(nal.len() + body.len()) {
            return false;
        }
        nal.extend_from_slice(body);
        if end {
            self.add_nal(nal)
        } else {
            self.fu = Some(nal);
            true
        }
    }

    fn within_limits(&self, pending: usize) -> bool {
        self.bytes.saturating_add(pending) <= MAX_ACCESS_UNIT_BYTES
    }

    fn add_nal(&mut self, nal: Vec<u8>) -> bool {
        if !self.within_limits(nal.len()) || self.nals.len() >= MAX_NALS_PER_ACCESS_UNIT {
            self.nals.clear();
            self.bytes = 0;
            return false;
        }
        if matches!(NalKind::of(nal[0]), NalKind::Prefix | NalKind::Pacsi) {
            return true;
        }
        self.bytes += nal.len();
        self.nals.push(nal);
        true
    }

    fn finish(&mut self, out: &mut Depacketized) {
        let nals = std::mem::take(&mut self.nals);
        let timestamp = self.timestamp.take();
        let incomplete = self.fu.take().is_some();
        self.bytes = 0;
        let broken = std::mem::replace(&mut self.broken, false) || incomplete;
        let (Some(timestamp), false) = (timestamp, nals.is_empty()) else {
            if broken {
                self.stats.dropped_frames += 1;
                self.awaiting_keyframe = true;
                out.keyframe_needed = true;
            }
            return;
        };
        let unit = AccessUnit { timestamp, nals };
        if broken || (self.awaiting_keyframe && !unit.is_keyframe()) {
            self.stats.dropped_frames += 1;
            self.awaiting_keyframe = true;
            out.keyframe_needed = true;
            return;
        }
        self.awaiting_keyframe = false;
        self.stats.frames += 1;
        out.frames.push(unit);
    }
}

/// Sequence number, timestamp, marker and payload of an RTP packet, past
/// CSRCs and any header extension, without padding.
fn rtp_parts(packet: &[u8]) -> Option<(u16, u32, bool, &[u8])> {
    let header_len = rtp::full_header_len(packet)?;
    if (packet[0] >> 6) != 2 {
        return None;
    }
    let mut end = packet.len();
    if packet[0] & RTP_PADDING_BIT != 0 {
        let padding = usize::from(*packet.last()?);
        if padding == 0 || padding > end - header_len {
            return None;
        }
        end -= padding;
    }
    let seq = u16::from_be_bytes([packet[2], packet[3]]);
    let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let marker = packet[1] & RTP_MARKER_BIT != 0;
    Some((seq, timestamp, marker, &packet[header_len..end]))
}

/// A minimal 176x144 Baseline IDR frame (SPS, PPS, IDR slice) from ost, for
/// keeping a video stream alive without a camera or encoder. ost describes
/// it as black; no decoder has checked that here.
pub fn black_keyframe() -> Vec<Vec<u8>> {
    let sps = vec![0x67, 0x42, 0xC0, 0x0C, 0xDA, 0x0F, 0x0A, 0x68];
    let pps = vec![0x68, 0xCE, 0x38, 0x80];
    let mut idr = vec![0x65, 0x88, 0x80, 0x40];
    idr.extend(std::iter::repeat_n(0xFF, 25));
    idr.push(0x80);
    vec![sps, pps, idr]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(header: u8, len: usize, seed: u8) -> Vec<u8> {
        let mut n = vec![header];
        n.extend((0..len.saturating_sub(1)).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)));
        n
    }

    fn keyframe(seed: u8, idr_len: usize) -> Vec<Vec<u8>> {
        vec![
            nal(0x67, 12, seed),
            nal(0x68, 5, seed),
            nal(0x65, idr_len, seed),
        ]
    }

    fn plain(mtu: usize) -> Packetizer {
        Packetizer::new(0x1234_5678, 96, mtu, Wrapping::Plain).expect("packetizer")
    }

    fn feed(d: &mut Depacketizer, packets: &[Vec<u8>]) -> Vec<AccessUnit> {
        let mut frames = Vec::new();
        for p in packets {
            frames.extend(d.push_packet(p).frames);
        }
        frames
    }

    #[test]
    fn single_nal_packets_round_trip() {
        let mut p = plain(DEFAULT_MTU);
        let frame = keyframe(1, 300);
        let packets = p.packetize(&frame, 9000);
        assert_eq!(packets.len(), 3);
        assert!(packets[..2].iter().all(|p| p[1] & RTP_MARKER_BIT == 0));
        assert_ne!(packets[2][1] & RTP_MARKER_BIT, 0);
        let frames = feed(&mut Depacketizer::new(), &packets);
        assert_eq!(
            frames,
            vec![AccessUnit {
                timestamp: 9000,
                nals: frame
            }]
        );
    }

    #[test]
    fn fu_a_spans_many_packets_and_reassembles_exactly() {
        let mut p = plain(MIN_MTU);
        let frame = keyframe(2, 50_000);
        let packets = p.packetize(&frame, 1);
        assert!(packets.len() > 300);
        assert!(
            packets
                .iter()
                .all(|p| p.len() <= rtp::RTP_HEADER_SIZE + MIN_MTU)
        );
        let fu = &packets[2][rtp::RTP_HEADER_SIZE..];
        assert_eq!(fu[0] & NAL_TYPE_MASK, NAL_TYPE_FU_A);
        assert_eq!(fu[1], FU_START_BIT | NAL_TYPE_IDR);
        let frames = feed(&mut Depacketizer::new(), &packets);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].nals, frame);
        assert!(frames[0].is_keyframe());
    }

    #[test]
    fn stap_a_unpacks_every_nal() {
        let (sps, pps, idr) = (nal(0x67, 10, 3), nal(0x68, 4, 3), nal(0x65, 40, 3));
        let mut stap = vec![NAL_NRI_MASK | NAL_TYPE_STAP_A];
        for n in [&sps, &pps, &idr] {
            stap.extend_from_slice(&(n.len() as u16).to_be_bytes());
            stap.extend_from_slice(n);
        }
        let out = Depacketizer::new().push(7, 3000, true, &stap);
        assert_eq!(out.frames[0].nals, vec![sps, pps, idr]);
        assert!(!out.keyframe_needed);
    }

    #[test]
    fn microsoft_svc_wraps_with_pacsi_and_prefix_and_strips_them_again() {
        let mut p = Packetizer::new(
            1,
            PT_H264,
            DEFAULT_MTU,
            Wrapping::MicrosoftSvc(SvcConfig::default()),
        )
        .expect("packetizer");
        let frame = keyframe(4, 3000);
        let packets = p.packetize(&frame, 6000);
        let kinds: Vec<NalKind> = packets
            .iter()
            .map(|p| NalKind::of(p[rtp::RTP_HEADER_SIZE]))
            .collect();
        assert_eq!(
            &kinds[..4],
            &[NalKind::Pacsi, NalKind::Sps, NalKind::Pps, NalKind::Prefix]
        );
        assert!(kinds[4..].iter().all(|k| *k == NalKind::FuA));
        assert_eq!(packets[0][1] & 0x7F, PT_H264);
        let frames = feed(&mut Depacketizer::new(), &packets);
        assert_eq!(frames[0].nals, frame, "PACSI and prefix are not handed on");
    }

    #[test]
    fn a_lost_packet_drops_the_frame_and_asks_for_a_keyframe() {
        let mut p = plain(MIN_MTU);
        let mut d = Depacketizer::new();
        assert_eq!(feed(&mut d, &p.packetize(&keyframe(5, 500), 0)).len(), 1);
        let mut delta = p.packetize(&[nal(0x41, 600, 5)], 3000);
        delta.remove(2);
        let mut asked = false;
        let mut shown = Vec::new();
        for packet in &delta {
            let out = d.push_packet(packet);
            asked |= out.keyframe_needed;
            shown.extend(out.frames);
        }
        assert!(asked);
        assert!(shown.is_empty());
        let next_delta = p.packetize(&[nal(0x41, 50, 6)], 6000);
        let out = d.push_packet(&next_delta[0]);
        assert!(
            out.frames.is_empty(),
            "frames after a loss wait for a keyframe"
        );
        assert!(out.keyframe_needed);
        assert_eq!(feed(&mut d, &p.packetize(&keyframe(7, 100), 9000)).len(), 1);
        assert_eq!(
            feed(&mut d, &p.packetize(&[nal(0x41, 50, 8)], 12000)).len(),
            1
        );
        let stats = d.stats();
        assert_eq!(stats.lost_packets, 1);
        assert_eq!(stats.dropped_frames, 2);
    }

    #[test]
    fn starts_by_waiting_for_a_keyframe() {
        let mut p = plain(DEFAULT_MTU);
        let mut d = Depacketizer::new();
        let out = d.push_packet(&p.packetize(&[nal(0x41, 50, 1)], 0)[0]);
        assert!(out.frames.is_empty());
        assert!(out.keyframe_needed);
    }

    #[test]
    fn late_and_duplicate_packets_are_ignored() {
        let mut p = plain(DEFAULT_MTU);
        let packets = p.packetize(&keyframe(9, 100), 0);
        let mut d = Depacketizer::new();
        feed(&mut d, &packets);
        let out = d.push_packet(&packets[1]);
        assert_eq!(out, Depacketized::default());
        assert_eq!(d.stats().late_packets, 1);
    }

    #[test]
    fn hostile_payloads_never_panic_and_count_as_loss() {
        let hostile: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x80],
            vec![NAL_TYPE_FU_A],
            vec![NAL_TYPE_FU_A, FU_START_BIT],
            vec![NAL_TYPE_FU_A, FU_START_BIT | FU_END_BIT | 5, 1],
            vec![NAL_TYPE_FU_A, FU_END_BIT | 5, 1],
            vec![NAL_TYPE_FU_A, FU_START_BIT | 28, 1],
            vec![NAL_TYPE_STAP_A],
            vec![NAL_TYPE_STAP_A, 0x00],
            vec![NAL_TYPE_STAP_A, 0xFF, 0xFF, 0x67],
            vec![NAL_TYPE_STAP_A, 0x00, 0x00],
            vec![25, 1, 2, 3],
            vec![0],
        ];
        for (i, payload) in hostile.iter().enumerate() {
            let mut d = Depacketizer::new();
            let out = d.push(i as u16, 0, true, payload);
            assert!(out.frames.is_empty(), "payload {i}");
            assert!(out.keyframe_needed, "payload {i}");
        }
        for len in 0..rtp::RTP_HEADER_SIZE + 4 {
            let mut packet = vec![0xBF; len];
            if len > 0 {
                packet[0] = 0x9F;
            }
            let _ = Depacketizer::new().push_packet(&packet);
        }
        let mut padded = rtp::encode(96, 1, 0, 1, &[0x65, 1, 2]);
        padded[0] |= RTP_PADDING_BIT;
        padded.push(200);
        assert!(Depacketizer::new().push_packet(&padded).frames.is_empty());
    }

    #[test]
    fn an_oversized_frame_is_dropped_not_buffered() {
        let mut d = Depacketizer::new();
        let piece = vec![0xAB; 60_000];
        let mut fu = vec![NAL_NRI_MASK | NAL_TYPE_FU_A, FU_START_BIT | NAL_TYPE_IDR];
        fu.extend_from_slice(&piece);
        assert!(d.push(0, 0, false, &fu).frames.is_empty());
        let mut middle = vec![NAL_NRI_MASK | NAL_TYPE_FU_A, NAL_TYPE_IDR];
        middle.extend_from_slice(&piece);
        let mut asked = false;
        for seq in 1..=(MAX_ACCESS_UNIT_BYTES / piece.len() + 2) as u16 {
            asked |= d.push(seq, 0, false, &middle).keyframe_needed;
        }
        assert!(asked);
        assert!(d.fu.is_none() && d.bytes == 0 && d.nals.is_empty());
    }

    #[test]
    fn annex_b_splits_three_and_four_byte_start_codes() {
        let stream = [
            0xFF, 0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 0, 5,
        ];
        let nals = split_annex_b(&stream);
        assert_eq!(nals, vec![&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 4, 0, 5]]);
        let frame = keyframe(1, 20);
        let joined = to_annex_b(&frame);
        let back: Vec<Vec<u8>> = split_annex_b(&joined)
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect();
        assert_eq!(back, frame);
        assert!(split_annex_b(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn black_keyframe_is_one_decodable_access_unit() {
        let unit = AccessUnit {
            timestamp: 0,
            nals: black_keyframe(),
        };
        assert!(unit.is_keyframe());
        let kinds: Vec<NalKind> = unit.nals.iter().map(|n| NalKind::of(n[0])).collect();
        assert_eq!(kinds, [NalKind::Sps, NalKind::Pps, NalKind::Idr]);
    }

    #[test]
    fn clock_ticks_at_90_khz() {
        let clock = VideoClock::new().expect("clock");
        let before = clock.now();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let ticks = clock.now().wrapping_sub(before);
        assert!(
            (4_500..4_500 + 90 * 200).contains(&ticks),
            "{ticks} ticks in 50 ms"
        );
    }

    #[test]
    fn refuses_tiny_mtu_and_bad_payload_type() {
        assert!(Packetizer::new(1, 96, MIN_MTU - 1, Wrapping::Plain).is_err());
        assert!(Packetizer::new(1, 128, DEFAULT_MTU, Wrapping::Plain).is_err());
    }
}
