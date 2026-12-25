// Ported from ost (https://github.com/eisbaw/ost, src/calling/srtp.rs at 0892144),
// MIT licensed; ost's notice is in LICENSE-ost next to this crate's Cargo.toml.

//! SRTP and SRTCP with `AES_CM_128_HMAC_SHA1_80` (RFC 3711), keyed from an
//! SDES `a=crypto` line (RFC 4568) or from a DTLS-SRTP export (RFC 5764).
//!
//! One [`SrtpContext`] covers one media stream in both directions: outbound
//! packets use the local keys, inbound packets the remote keys. Inbound
//! packets are checked against a 64-packet replay window, and the tag is
//! compared in constant time.

use aes::cipher::{KeyIvInit, StreamCipher};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use hmac::{Hmac, Mac};
use sha1::Sha1;

use crate::rtp;

type Aes128Ctr = ctr::Ctr128BE<aes::Aes128>;
type HmacSha1 = Hmac<Sha1>;

/// The only crypto suite this module speaks.
pub const CRYPTO_SUITE: &str = "AES_CM_128_HMAC_SHA1_80";

/// Length of the truncated HMAC-SHA1 tag on every SRTP and SRTCP packet.
pub const SRTP_AUTH_TAG_LEN: usize = 10;

const MASTER_KEY_LEN: usize = 16;
const MASTER_SALT_LEN: usize = 14;
const KEYING_MATERIAL_LEN: usize = MASTER_KEY_LEN + MASTER_SALT_LEN;
const SESSION_AUTH_KEY_LEN: usize = 20;
const AES_BLOCK_LEN: usize = 16;

const LABEL_CIPHER_KEY: u8 = 0x00;
const LABEL_AUTH_KEY: u8 = 0x01;
const LABEL_SALT: u8 = 0x02;
const LABEL_SRTCP_CIPHER_KEY: u8 = 0x03;
const LABEL_SRTCP_AUTH_KEY: u8 = 0x04;
const LABEL_SRTCP_SALT: u8 = 0x05;

const RTCP_HEADER_SIZE: usize = 8;
const SRTCP_INDEX_LEN: usize = 4;
const SRTCP_ENCRYPTED_FLAG: u32 = 0x8000_0000;
const SRTCP_INDEX_MASK: u32 = 0x7FFF_FFFF;

const REPLAY_WINDOW_LEN: u64 = 64;
const SEQ_HALF_RANGE: i32 = 0x8000;

/// Master key and salt from one SDP crypto line.
#[derive(Clone)]
pub struct SrtpKeyingMaterial {
    pub master_key: [u8; MASTER_KEY_LEN],
    pub master_salt: [u8; MASTER_SALT_LEN],
    pub tag: u32,
}

impl std::fmt::Debug for SrtpKeyingMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrtpKeyingMaterial")
            .field("tag", &self.tag)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct SessionKeys {
    cipher_key: [u8; MASTER_KEY_LEN],
    auth_key: [u8; SESSION_AUTH_KEY_LEN],
    salt: [u8; MASTER_SALT_LEN],
}

impl SessionKeys {
    fn derive(material: &SrtpKeyingMaterial, labels: [u8; 3]) -> Self {
        let [cipher, auth, salt] = labels;
        Self {
            cipher_key: prf(material, cipher),
            auth_key: prf(material, auth),
            salt: prf(material, salt),
        }
    }

    fn srtp(material: &SrtpKeyingMaterial) -> Self {
        Self::derive(material, [LABEL_CIPHER_KEY, LABEL_AUTH_KEY, LABEL_SALT])
    }

    fn srtcp(material: &SrtpKeyingMaterial) -> Self {
        Self::derive(
            material,
            [
                LABEL_SRTCP_CIPHER_KEY,
                LABEL_SRTCP_AUTH_KEY,
                LABEL_SRTCP_SALT,
            ],
        )
    }

    /// The same keys: a "new" key that is one already in use carries its
    /// replay state on, so it can't rewind the window.
    fn same(&self, other: &Self) -> bool {
        self.cipher_key == other.cipher_key
            && self.auth_key == other.auth_key
            && self.salt == other.salt
    }

    fn apply_keystream(&self, ssrc: u32, index: u64, data: &mut [u8]) {
        let iv = counter_iv(&self.salt, ssrc, index);
        let mut cipher = Aes128Ctr::new((&self.cipher_key).into(), (&iv).into());
        cipher.apply_keystream(data);
    }

    fn mac(&self, parts: &[&[u8]]) -> Result<HmacSha1> {
        let mut mac = HmacSha1::new_from_slice(&self.auth_key)
            .map_err(|_| anyhow!("HMAC-SHA1 rejected a 20-byte key"))?;
        for part in parts {
            mac.update(part);
        }
        Ok(mac)
    }

    fn tag(&self, parts: &[&[u8]]) -> Result<[u8; SRTP_AUTH_TAG_LEN]> {
        let full = self.mac(parts)?.finalize().into_bytes();
        let mut tag = [0u8; SRTP_AUTH_TAG_LEN];
        tag.copy_from_slice(&full[..SRTP_AUTH_TAG_LEN]);
        Ok(tag)
    }

    fn verify(&self, parts: &[&[u8]], tag: &[u8]) -> Result<()> {
        self.mac(parts)?
            .verify_truncated_left(tag)
            .map_err(|_| anyhow!("auth tag mismatch"))
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ReplayWindow {
    highest: Option<u64>,
    seen: u64,
}

impl ReplayWindow {
    fn check(&self, index: u64) -> Result<()> {
        let Some(highest) = self.highest else {
            return Ok(());
        };
        if index > highest {
            return Ok(());
        }
        let age = highest - index;
        if age >= REPLAY_WINDOW_LEN {
            bail!("packet is older than the replay window");
        }
        if self.seen & (1 << age) != 0 {
            bail!("replayed packet");
        }
        Ok(())
    }

    fn accept(&mut self, index: u64) {
        match self.highest {
            Some(highest) if index <= highest => self.seen |= 1 << (highest - index),
            Some(highest) => {
                let shift = index - highest;
                self.seen = if shift >= REPLAY_WINDOW_LEN {
                    0
                } else {
                    self.seen << shift
                };
                self.seen |= 1;
                self.highest = Some(index);
            }
            None => {
                self.seen = 1;
                self.highest = Some(index);
            }
        }
    }
}

/// Keys and counters for one media stream, both directions.
#[derive(Clone)]
pub struct SrtpContext {
    local: SessionKeys,
    remote: SessionKeys,
    local_srtcp: SessionKeys,
    remote_srtcp: SessionKeys,
    local_roc: u32,
    local_srtcp_index: u32,
    remote_window: ReplayWindow,
    remote_srtcp_window: ReplayWindow,
    /// The peer's last proven keys, kept from a rekey until an SRTP packet
    /// authenticates under the new key.
    previous: Option<Box<PreviousRemote>>,
    /// No SRTCP packet has authenticated under the newest key yet, so its
    /// index may have started over.
    srtcp_unproven: bool,
}

/// The peer's proven inbound keys and replay state from before a rekey.
#[derive(Clone)]
struct PreviousRemote {
    srtp: SessionKeys,
    srtcp: SessionKeys,
    window: ReplayWindow,
    srtcp_window: ReplayWindow,
}

impl std::fmt::Debug for SrtpContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrtpContext")
            .field("local_roc", &self.local_roc)
            .field("local_srtcp_index", &self.local_srtcp_index)
            .finish_non_exhaustive()
    }
}

/// Parse `a=crypto` or `a=cryptoscale` with `AES_CM_128_HMAC_SHA1_80`.
///
/// Accepted shapes:
/// - `a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:<base64>|2^31|1:1`
/// - `a=crypto:3 AES_CM_128_HMAC_SHA1_80 inline:<base64>|2^31`
/// - `a=cryptoscale:1 client AES_CM_128_HMAC_SHA1_80 inline:<base64>|2^31|1:1`
pub fn parse_crypto_line(line: &str) -> Result<SrtpKeyingMaterial> {
    let line = line.trim();
    let rest = line
        .strip_prefix("a=crypto:")
        .or_else(|| line.strip_prefix("a=cryptoscale:"))
        .context("not a crypto line")?;

    let mut tokens = rest.split_whitespace();
    let tag = tokens
        .next()
        .context("crypto line has no tag")?
        .parse::<u32>()
        .context("crypto tag is not a number")?;
    if !tokens.clone().any(|t| t == CRYPTO_SUITE) {
        bail!("crypto line does not offer {CRYPTO_SUITE}");
    }

    let key_params = tokens
        .find_map(|t| t.strip_prefix("inline:"))
        .context("crypto line has no inline: key")?;
    let b64_key = key_params.split('|').next().unwrap_or(key_params);

    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64_key)
        .context("SRTP key is not base64")?;
    if decoded.len() != KEYING_MATERIAL_LEN {
        bail!(
            "SRTP keying material is {} bytes, {CRYPTO_SUITE} needs {KEYING_MATERIAL_LEN}",
            decoded.len()
        );
    }

    let mut master_key = [0u8; MASTER_KEY_LEN];
    let mut master_salt = [0u8; MASTER_SALT_LEN];
    master_key.copy_from_slice(&decoded[..MASTER_KEY_LEN]);
    master_salt.copy_from_slice(&decoded[MASTER_KEY_LEN..]);

    Ok(SrtpKeyingMaterial {
        master_key,
        master_salt,
        tag,
    })
}

/// Build a context from our keys (outbound) and the peer's (inbound).
pub fn create_context(local: &SrtpKeyingMaterial, remote: &SrtpKeyingMaterial) -> SrtpContext {
    SrtpContext {
        local: SessionKeys::srtp(local),
        remote: SessionKeys::srtp(remote),
        local_srtcp: SessionKeys::srtcp(local),
        remote_srtcp: SessionKeys::srtcp(remote),
        local_roc: 0,
        local_srtcp_index: 0,
        remote_window: ReplayWindow::default(),
        remote_srtcp_window: ReplayWindow::default(),
        previous: None,
        srtcp_unproven: false,
    }
}

/// Switches the inbound direction to the peer's new key, as after a
/// renegotiation that rekeyed the far end. Until an SRTP packet
/// authenticates under the new key, each inbound packet is tried with the
/// new key and the rollover counter carried over (the peer kept its
/// sequence numbers), then with a fresh counter (it started over), then
/// with the last proven key (it was sent before the switch); old-key
/// packets keep the carried counter moving. The first new-key success
/// settles it and drops the old key, for SRTCP too. A second rekey before
/// the first is proven keeps the proven key as the fallback. A key that is
/// the one in use, or the proven one, keeps its replay window, so a reused
/// key can't replay what it already carried. Our outbound
/// keys, rollover counter and SRTCP index carry on, so the peer keeps
/// decrypting what we send.
pub fn rekey_remote(ctx: &mut SrtpContext, remote: &SrtpKeyingMaterial) {
    let newer = SessionKeys::srtp(remote);
    if let Some(proven) = ctx.previous.as_ref().filter(|p| p.srtp.same(&newer)) {
        let proven = proven.as_ref().clone();
        ctx.remote = proven.srtp;
        ctx.remote_srtcp = proven.srtcp;
        ctx.remote_window = proven.window;
        ctx.remote_srtcp_window = proven.srtcp_window;
        ctx.previous = None;
        ctx.srtcp_unproven = false;
        return;
    }
    if ctx.previous.is_none() && ctx.remote.same(&newer) {
        return;
    }
    let srtp = std::mem::replace(&mut ctx.remote, newer);
    let srtcp = std::mem::replace(&mut ctx.remote_srtcp, SessionKeys::srtcp(remote));
    match &ctx.previous {
        Some(proven) => {
            ctx.remote_window = proven.window;
            ctx.remote_srtcp_window = proven.srtcp_window;
        }
        None => {
            ctx.previous = Some(Box::new(PreviousRemote {
                srtp,
                srtcp,
                window: ctx.remote_window,
                srtcp_window: ctx.remote_srtcp_window,
            }));
        }
    }
    ctx.srtcp_unproven = true;
}

/// Switches the outbound direction to a new key of ours, as a new key
/// exchange (a fresh DTLS association) gives. The peer keys a new context
/// for it, so the rollover counter and SRTCP index start over with it.
/// Inbound keys and state are left alone.
pub fn rekey_local(ctx: &mut SrtpContext, local: &SrtpKeyingMaterial) {
    ctx.local = SessionKeys::srtp(local);
    ctx.local_srtcp = SessionKeys::srtcp(local);
    ctx.local_roc = 0;
    ctx.local_srtcp_index = 0;
}

/// Checks and decrypts `srtp_packet` with `keys` against `window`, without
/// changing anything; returns the plain packet and its index.
fn open_srtp(
    keys: &SessionKeys,
    window: &ReplayWindow,
    srtp_packet: &[u8],
) -> Result<(Vec<u8>, u64)> {
    let (authenticated, tag) = srtp_packet.split_at(srtp_packet.len() - SRTP_AUTH_TAG_LEN);
    let (ssrc, seq) = ssrc_and_seq(authenticated);
    let index = estimate_index(window.highest, seq);
    let roc = (index >> 16) as u32;
    window.check(index).context("SRTP")?;
    keys.verify(&[authenticated, &roc.to_be_bytes()], tag)
        .context("SRTP")?;
    let header_len =
        rtp::full_header_len(authenticated).context("SRTP packet has a truncated RTP header")?;
    let mut out = authenticated.to_vec();
    keys.apply_keystream(ssrc, index, &mut out[header_len..]);
    Ok((out, index))
}

/// Checks and decrypts `srtcp_packet` with `keys` against `window`,
/// without changing anything; returns the plain packet and its index.
fn open_srtcp(
    keys: &SessionKeys,
    window: &ReplayWindow,
    srtcp_packet: &[u8],
) -> Result<(Vec<u8>, u64)> {
    let (authenticated, tag) = srtcp_packet.split_at(srtcp_packet.len() - SRTP_AUTH_TAG_LEN);
    let (rtcp, e_index) = authenticated.split_at(authenticated.len() - SRTCP_INDEX_LEN);
    let e_index = u32::from_be_bytes([e_index[0], e_index[1], e_index[2], e_index[3]]);
    let encrypted = e_index & SRTCP_ENCRYPTED_FLAG != 0;
    let index = u64::from(e_index & SRTCP_INDEX_MASK);
    window.check(index).context("SRTCP")?;
    keys.verify(&[authenticated], tag).context("SRTCP")?;
    let mut out = rtcp.to_vec();
    if encrypted {
        let ssrc = rtcp_ssrc(rtcp);
        keys.apply_keystream(ssrc, index, &mut out[RTCP_HEADER_SIZE..]);
    }
    Ok((out, index))
}

/// Encrypt and tag an RTP packet: header, encrypted payload, 10-byte tag.
///
/// Packets must be passed in sequence order; the rollover counter steps
/// after sequence number 0xFFFF.
pub fn protect(ctx: &mut SrtpContext, rtp_packet: &[u8]) -> Result<Vec<u8>> {
    let header_len = rtp::full_header_len(rtp_packet).context("RTP packet too short for SRTP")?;
    let (ssrc, seq) = ssrc_and_seq(rtp_packet);
    let roc = ctx.local_roc;
    let index = packet_index(roc, seq);

    let mut out = Vec::with_capacity(rtp_packet.len() + SRTP_AUTH_TAG_LEN);
    out.extend_from_slice(rtp_packet);
    ctx.local
        .apply_keystream(ssrc, index, &mut out[header_len..]);
    let tag = ctx.local.tag(&[&out, &roc.to_be_bytes()])?;
    out.extend_from_slice(&tag);

    if seq == u16::MAX {
        ctx.local_roc = roc
            .checked_add(1)
            .context("SRTP packet index exhausted; rekey the stream")?;
    }
    Ok(out)
}

/// Check and decrypt an SRTP packet back to plain RTP.
///
/// Fails on a bad tag, a replayed packet, or one older than the 64-packet
/// window; the context is left unchanged when it fails.
pub fn unprotect(ctx: &mut SrtpContext, srtp_packet: &[u8]) -> Result<Vec<u8>> {
    if srtp_packet.len() < rtp::RTP_HEADER_SIZE + SRTP_AUTH_TAG_LEN {
        bail!("SRTP packet too short");
    }
    let first = open_srtp(&ctx.remote, &ctx.remote_window, srtp_packet);
    if ctx.previous.is_none() || first.is_ok() {
        let (out, index) = first?;
        ctx.remote_window.accept(index);
        ctx.previous = None;
        return Ok(out);
    }
    let fresh = ReplayWindow::default();
    if let Ok((out, index)) = open_srtp(&ctx.remote, &fresh, srtp_packet) {
        ctx.remote_window = fresh;
        ctx.remote_window.accept(index);
        ctx.previous = None;
        return Ok(out);
    }
    let previous = ctx
        .previous
        .as_mut()
        .context("SRTP: no previous key to fall back to")?;
    let (out, index) = open_srtp(&previous.srtp, &previous.window, srtp_packet)?;
    previous.window.accept(index);
    ctx.remote_window.accept(index);
    Ok(out)
}

/// Encrypt and tag an RTCP packet: header, encrypted payload, E flag and
/// 31-bit index, 10-byte tag.
pub fn protect_rtcp(ctx: &mut SrtpContext, rtcp_packet: &[u8]) -> Result<Vec<u8>> {
    if rtcp_packet.len() < RTCP_HEADER_SIZE {
        bail!("RTCP packet too short for SRTCP");
    }
    let index = ctx.local_srtcp_index;
    if index > SRTCP_INDEX_MASK {
        bail!("SRTCP index exhausted; rekey the stream");
    }
    let ssrc = rtcp_ssrc(rtcp_packet);

    let mut out = Vec::with_capacity(rtcp_packet.len() + SRTCP_INDEX_LEN + SRTP_AUTH_TAG_LEN);
    out.extend_from_slice(rtcp_packet);
    ctx.local_srtcp
        .apply_keystream(ssrc, u64::from(index), &mut out[RTCP_HEADER_SIZE..]);
    out.extend_from_slice(&(SRTCP_ENCRYPTED_FLAG | index).to_be_bytes());
    let tag = ctx.local_srtcp.tag(&[&out])?;
    out.extend_from_slice(&tag);

    ctx.local_srtcp_index = index + 1;
    Ok(out)
}

/// Check and decrypt an SRTCP packet back to plain RTCP.
///
/// Fails on a bad tag, a replayed packet, or one older than the 64-packet
/// window; the context is left unchanged when it fails.
pub fn unprotect_rtcp(ctx: &mut SrtpContext, srtcp_packet: &[u8]) -> Result<Vec<u8>> {
    if srtcp_packet.len() < RTCP_HEADER_SIZE + SRTCP_INDEX_LEN + SRTP_AUTH_TAG_LEN {
        bail!("SRTCP packet too short");
    }
    let first = open_srtcp(&ctx.remote_srtcp, &ctx.remote_srtcp_window, srtcp_packet);
    if !ctx.srtcp_unproven || first.is_ok() {
        let (out, index) = first?;
        ctx.remote_srtcp_window.accept(index);
        ctx.srtcp_unproven = false;
        return Ok(out);
    }
    let fresh = ReplayWindow::default();
    if let Ok((out, index)) = open_srtcp(&ctx.remote_srtcp, &fresh, srtcp_packet) {
        ctx.remote_srtcp_window = fresh;
        ctx.remote_srtcp_window.accept(index);
        ctx.srtcp_unproven = false;
        return Ok(out);
    }
    let previous = ctx
        .previous
        .as_mut()
        .context("SRTCP: the old key went with the first new-key SRTP packet")?;
    let (out, index) = open_srtcp(&previous.srtcp, &previous.srtcp_window, srtcp_packet)?;
    previous.srtcp_window.accept(index);
    ctx.remote_srtcp_window.accept(index);
    Ok(out)
}

fn ssrc_and_seq(rtp_packet: &[u8]) -> (u32, u16) {
    let seq = u16::from_be_bytes([rtp_packet[2], rtp_packet[3]]);
    let ssrc = u32::from_be_bytes([rtp_packet[8], rtp_packet[9], rtp_packet[10], rtp_packet[11]]);
    (ssrc, seq)
}

fn rtcp_ssrc(rtcp_packet: &[u8]) -> u32 {
    u32::from_be_bytes([
        rtcp_packet[4],
        rtcp_packet[5],
        rtcp_packet[6],
        rtcp_packet[7],
    ])
}

fn packet_index(roc: u32, seq: u16) -> u64 {
    (u64::from(roc) << 16) | u64::from(seq)
}

/// RFC 3711 appendix A: pick the rollover counter that puts `seq` closest
/// to the highest index accepted so far.
fn estimate_index(highest: Option<u64>, seq: u16) -> u64 {
    let Some(highest) = highest else {
        return packet_index(0, seq);
    };
    let roc = (highest >> 16) as u32;
    let s_l = i32::from(highest as u16);
    let seq_i = i32::from(seq);
    let v = if s_l < SEQ_HALF_RANGE {
        if seq_i - s_l > SEQ_HALF_RANGE {
            roc.saturating_sub(1)
        } else {
            roc
        }
    } else if s_l - SEQ_HALF_RANGE > seq_i {
        roc.wrapping_add(1)
    } else {
        roc
    };
    packet_index(v, seq)
}

/// RFC 3711 4.1.1: (salt << 16) XOR (SSRC << 64) XOR (index << 16).
fn counter_iv(salt: &[u8; MASTER_SALT_LEN], ssrc: u32, index: u64) -> [u8; AES_BLOCK_LEN] {
    let mut iv = [0u8; AES_BLOCK_LEN];
    iv[4..8].copy_from_slice(&ssrc.to_be_bytes());
    iv[8..14].copy_from_slice(&index.to_be_bytes()[2..]);
    for (byte, salt_byte) in iv.iter_mut().zip(salt) {
        *byte ^= salt_byte;
    }
    iv
}

/// RFC 3711 4.3.1 with key_derivation_rate 0: AES-CM keystream with
/// IV = (master_salt XOR label << 48) << 16.
fn prf<const N: usize>(material: &SrtpKeyingMaterial, label: u8) -> [u8; N] {
    let mut iv = [0u8; AES_BLOCK_LEN];
    iv[..MASTER_SALT_LEN].copy_from_slice(&material.master_salt);
    iv[7] ^= label;
    let mut out = [0u8; N];
    let mut cipher = Aes128Ctr::new((&material.master_key).into(), (&iv).into());
    cipher.apply_keystream(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn material(key: &str, salt: &str) -> SrtpKeyingMaterial {
        SrtpKeyingMaterial {
            master_key: hex(key).try_into().unwrap(),
            master_salt: hex(salt).try_into().unwrap(),
            tag: 1,
        }
    }

    fn rfc3711_b3_material() -> SrtpKeyingMaterial {
        material(
            "E1F97A0D3E018BE0D64FA32C06DE4139",
            "0EC675AD498AFEEBB6960B3AABE6",
        )
    }

    fn test_material() -> SrtpKeyingMaterial {
        let mut key = [0u8; 16];
        let mut salt = [0u8; 14];
        for (i, b) in key.iter_mut().enumerate() {
            *b = i as u8;
        }
        for (i, b) in salt.iter_mut().enumerate() {
            *b = (16 + i) as u8;
        }
        SrtpKeyingMaterial {
            master_key: key,
            master_salt: salt,
            tag: 2,
        }
    }

    fn pair() -> (SrtpContext, SrtpContext) {
        let m = test_material();
        (create_context(&m, &m), create_context(&m, &m))
    }

    fn rtcp_sender_report(ssrc: u32) -> Vec<u8> {
        let mut pkt = vec![0u8; 28];
        pkt[0] = 0x80;
        pkt[1] = 200;
        pkt[3] = 6;
        pkt[4..8].copy_from_slice(&ssrc.to_be_bytes());
        pkt
    }

    #[test]
    fn rfc3711_b3_session_keys() {
        let keys = SessionKeys::srtp(&rfc3711_b3_material());
        assert_eq!(
            keys.cipher_key.to_vec(),
            hex("C61E7A93744F39EE10734AFE3FF7A087")
        );
        assert_eq!(keys.salt.to_vec(), hex("30CBBC08863D8C85D49DB34A9AE1"));
        assert_eq!(
            keys.auth_key.to_vec(),
            hex("CEBE321F6FF7716B6FD4AB49AF256A156D38BAA4")
        );
    }

    #[test]
    fn rfc3711_b2_aes_cm_keystream() {
        let keys = SessionKeys {
            cipher_key: hex("2B7E151628AED2A6ABF7158809CF4F3C").try_into().unwrap(),
            auth_key: [0; SESSION_AUTH_KEY_LEN],
            salt: hex("F0F1F2F3F4F5F6F7F8F9FAFBFCFD").try_into().unwrap(),
        };
        let mut stream = [0u8; 48];
        keys.apply_keystream(0, 0, &mut stream);
        assert_eq!(
            stream.to_vec(),
            hex("E03EAD0935C95E80E166B16DD92B4EB4
                 D23513162B02D0F72A43A2FE4A5F97AB
                 41E95B3BB0A2E8DD477901E4FCA894C0")
        );
    }

    #[test]
    fn libsrtp_reference_packet_protects_and_unprotects() {
        let m = rfc3711_b3_material();
        let plain = hex("800F1234DECAFBADCAFEBABE ABABABABABABABABABABABABABABABAB");
        let expected = hex("800F1234DECAFBADCAFEBABE 4E55DC4CE79978D88CA4D215949D2402
             B78D6ACC99EA179B8DBB");
        let mut tx = create_context(&m, &m);
        assert_eq!(protect(&mut tx, &plain).unwrap(), expected);
        let mut rx = create_context(&m, &m);
        assert_eq!(unprotect(&mut rx, &expected).unwrap(), plain);
    }

    #[test]
    fn parses_crypto_line() {
        let b64 = base64::engine::general_purpose::STANDARD.encode([0xABu8; 30]);
        let line = format!("a=crypto:2 AES_CM_128_HMAC_SHA1_80 inline:{b64}|2^31|1:1");
        let m = parse_crypto_line(&line).unwrap();
        assert_eq!(m.tag, 2);
        assert_eq!(m.master_key, [0xAB; 16]);
        assert_eq!(m.master_salt, [0xAB; 14]);
    }

    #[test]
    fn parses_cryptoscale_line() {
        let b64 = base64::engine::general_purpose::STANDARD.encode([0xCD; 30]);
        let line = format!("a=cryptoscale:1 client AES_CM_128_HMAC_SHA1_80 inline:{b64}|2^31|1:1");
        assert_eq!(parse_crypto_line(&line).unwrap().tag, 1);
    }

    #[test]
    fn rejects_crypto_line_for_other_suite() {
        let b64 = base64::engine::general_purpose::STANDARD.encode([0xAB; 30]);
        let line = format!("a=crypto:1 AES_CM_128_HMAC_SHA1_32 inline:{b64}");
        assert!(parse_crypto_line(&line).is_err());
    }

    #[test]
    fn rejects_crypto_line_with_wrong_key_length() {
        let b64 = base64::engine::general_purpose::STANDARD.encode([0xAB; 46]);
        let line = format!("a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{b64}");
        assert!(parse_crypto_line(&line).is_err());
    }

    #[test]
    fn debug_output_hides_keys() {
        let m = test_material();
        let shown = format!("{m:?} {:?}", create_context(&m, &m));
        assert!(!shown.contains("master_key"));
        assert!(!shown.contains("cipher_key"));
    }

    #[test]
    fn srtp_round_trip() {
        let (mut tx, mut rx) = pair();
        let payload = [0xFF; 160];
        let pkt = rtp::encode(rtp::PT_PCMU, 1, 160, 0xDEAD_BEEF, &payload);
        let srtp = protect(&mut tx, &pkt).unwrap();
        assert_eq!(srtp.len(), pkt.len() + SRTP_AUTH_TAG_LEN);
        assert_ne!(
            &srtp[rtp::RTP_HEADER_SIZE..srtp.len() - SRTP_AUTH_TAG_LEN],
            payload
        );
        assert_eq!(unprotect(&mut rx, &srtp).unwrap(), pkt);
    }

    #[test]
    fn srtp_rejects_bad_tag() {
        let (mut tx, mut rx) = pair();
        let mut srtp =
            protect(&mut tx, &rtp::encode(rtp::PT_PCMU, 1, 160, 1, &[0xFF; 160])).unwrap();
        let last = srtp.len() - 1;
        srtp[last] ^= 0xFF;
        assert!(unprotect(&mut rx, &srtp).is_err());
    }

    #[test]
    fn srtp_rejects_replayed_packet() {
        let (mut tx, mut rx) = pair();
        let srtp = protect(&mut tx, &rtp::encode(rtp::PT_PCMU, 7, 0, 1, &[1; 20])).unwrap();
        unprotect(&mut rx, &srtp).unwrap();
        assert!(unprotect(&mut rx, &srtp).is_err());
    }

    #[test]
    fn srtp_accepts_reordered_packets_inside_window() {
        let (mut tx, mut rx) = pair();
        let packets: Vec<_> = (100u16..110)
            .map(|seq| protect(&mut tx, &rtp::encode(rtp::PT_PCMU, seq, 0, 1, &[2; 20])).unwrap())
            .collect();
        unprotect(&mut rx, &packets[9]).unwrap();
        unprotect(&mut rx, &packets[3]).unwrap();
        unprotect(&mut rx, &packets[0]).unwrap();
        assert!(unprotect(&mut rx, &packets[3]).is_err());
    }

    #[test]
    fn srtp_rejects_packet_older_than_window() {
        let (mut tx, mut rx) = pair();
        let old = protect(&mut tx, &rtp::encode(rtp::PT_PCMU, 1, 0, 1, &[3; 20])).unwrap();
        let new = protect(&mut tx, &rtp::encode(rtp::PT_PCMU, 200, 0, 1, &[3; 20])).unwrap();
        unprotect(&mut rx, &new).unwrap();
        assert!(unprotect(&mut rx, &old).is_err());
    }

    #[test]
    fn srtp_first_packet_with_sequence_zero() {
        let (mut tx, mut rx) = pair();
        let first = protect(&mut tx, &rtp::encode(rtp::PT_PCMU, 0, 0, 1, &[4; 20])).unwrap();
        unprotect(&mut rx, &first).unwrap();
        let second = protect(&mut tx, &rtp::encode(rtp::PT_PCMU, 1, 0, 1, &[4; 20])).unwrap();
        unprotect(&mut rx, &second).unwrap();
    }

    #[test]
    fn srtp_follows_rollover_including_late_packet() {
        let (mut tx, mut rx) = pair();
        let mut sealed = Vec::new();
        for seq in [0xFFFDu16, 0xFFFE, 0xFFFF, 0, 1] {
            sealed.push(protect(&mut tx, &rtp::encode(rtp::PT_PCMU, seq, 0, 1, &[5; 20])).unwrap());
        }
        unprotect(&mut rx, &sealed[0]).unwrap();
        unprotect(&mut rx, &sealed[1]).unwrap();
        unprotect(&mut rx, &sealed[3]).unwrap();
        unprotect(&mut rx, &sealed[4]).unwrap();
        unprotect(&mut rx, &sealed[2]).unwrap();
    }

    #[test]
    fn srtp_failed_packet_leaves_context_unchanged() {
        let (mut tx, mut rx) = pair();
        let good = protect(&mut tx, &rtp::encode(rtp::PT_PCMU, 10, 0, 1, &[6; 20])).unwrap();
        let mut forged =
            protect(&mut tx, &rtp::encode(rtp::PT_PCMU, 40000, 0, 1, &[6; 20])).unwrap();
        let last = forged.len() - 1;
        forged[last] ^= 1;
        assert!(unprotect(&mut rx, &forged).is_err());
        unprotect(&mut rx, &good).unwrap();
    }

    #[test]
    fn a_rekeyed_peer_is_heard_and_still_hears_us() {
        let ours = test_material();
        let mut theirs = test_material();
        theirs.master_key = [0x42; 16];
        let mut us = create_context(&ours, &ours);
        let mut them_before = create_context(&ours, &ours);
        let from_them = protect(&mut them_before, &rtp::encode(0, 900, 0, 2, &[7; 20])).unwrap();
        unprotect(&mut us, &from_them).unwrap();
        for seq in 0..5u16 {
            protect(&mut us, &rtp::encode(0, seq, 0, 1, &[8; 20])).unwrap();
        }

        let mut them_after = create_context(&theirs, &ours);
        rekey_remote(&mut us, &theirs);
        let rekeyed = protect(&mut them_after, &rtp::encode(0, 3, 0, 2, &[9; 20])).unwrap();
        assert_eq!(
            unprotect(&mut us, &rekeyed).unwrap()[rtp::RTP_HEADER_SIZE..],
            [9; 20]
        );
        assert!(unprotect(&mut us, &from_them).is_err());
        let ours_next = protect(&mut us, &rtp::encode(0, 5, 0, 1, &[10; 20])).unwrap();
        unprotect(&mut them_after, &ours_next).unwrap();
        let report = protect_rtcp(&mut them_after, &rtcp_sender_report(2)).unwrap();
        unprotect_rtcp(&mut us, &report).unwrap();
    }

    #[test]
    fn our_new_key_reaches_a_peer_that_keyed_a_fresh_context_for_it() {
        let ours = test_material();
        let (mut us, mut them) = (create_context(&ours, &ours), create_context(&ours, &ours));
        for seq in [0xFFFEu16, 0xFFFF, 0] {
            let sealed = protect(&mut us, &rtp::encode(0, seq, 0, 1, &[1; 20])).unwrap();
            unprotect(&mut them, &sealed).unwrap();
        }
        protect_rtcp(&mut us, &rtcp_sender_report(1)).unwrap();
        rekey_local(&mut us, &other_material());
        let mut fresh = create_context(&ours, &other_material());
        let sealed = protect(&mut us, &rtp::encode(0, 1, 0, 1, &[3; 20])).unwrap();
        assert_eq!(
            unprotect(&mut fresh, &sealed).unwrap()[rtp::RTP_HEADER_SIZE..],
            [3; 20]
        );
        assert!(
            unprotect(&mut them, &sealed).is_err(),
            "the old key no longer opens it"
        );
        let report = protect_rtcp(&mut us, &rtcp_sender_report(1)).unwrap();
        unprotect_rtcp(&mut fresh, &report).unwrap();
    }

    fn other_material() -> SrtpKeyingMaterial {
        let mut m = test_material();
        m.master_key = [0x42; 16];
        m
    }

    /// A peer whose sequence numbers wrapped (rollover counter 1), and us
    /// having heard all of it.
    fn wrapped_peer() -> (SrtpContext, SrtpContext) {
        let m = test_material();
        let (mut them, mut us) = (create_context(&m, &m), create_context(&m, &m));
        for seq in [0xFFFEu16, 0xFFFF, 0, 1] {
            let sealed = protect(&mut them, &rtp::encode(0, seq, 0, 2, &[1; 20])).unwrap();
            unprotect(&mut us, &sealed).unwrap();
        }
        (them, us)
    }

    #[test]
    fn a_rekey_after_a_wrap_follows_a_peer_that_kept_its_sequence() {
        let (them, mut us) = wrapped_peer();
        let mut rekeyed = them.clone();
        rekeyed.local = SessionKeys::srtp(&other_material());
        rekey_remote(&mut us, &other_material());
        for seq in 2..6u16 {
            let sealed = protect(&mut rekeyed, &rtp::encode(0, seq, 0, 2, &[2; 20])).unwrap();
            assert_eq!(
                unprotect(&mut us, &sealed).unwrap()[rtp::RTP_HEADER_SIZE..],
                [2; 20]
            );
        }
    }

    #[test]
    fn a_rekey_after_a_wrap_follows_a_peer_that_started_over() {
        let (_, mut us) = wrapped_peer();
        let mut fresh = create_context(&other_material(), &test_material());
        rekey_remote(&mut us, &other_material());
        for seq in 100..104u16 {
            let sealed = protect(&mut fresh, &rtp::encode(0, seq, 0, 3, &[3; 20])).unwrap();
            unprotect(&mut us, &sealed).unwrap();
        }
    }

    #[test]
    fn packets_sent_before_the_rekey_still_play_until_the_new_key_arrives() {
        let (mut them, mut us) = wrapped_peer();
        let late = protect(&mut them, &rtp::encode(0, 2, 0, 2, &[4; 20])).unwrap();
        let later = protect(&mut them, &rtp::encode(0, 3, 0, 2, &[4; 20])).unwrap();
        rekey_remote(&mut us, &other_material());
        unprotect(&mut us, &late).unwrap();
        let mut rekeyed = create_context(&other_material(), &test_material());
        let new = protect(&mut rekeyed, &rtp::encode(0, 9, 0, 4, &[5; 20])).unwrap();
        unprotect(&mut us, &new).unwrap();
        assert!(
            unprotect(&mut us, &later).is_err(),
            "old key gone once settled"
        );
        assert!(us.previous.is_none());
        let old_report = protect_rtcp(&mut them, &rtcp_sender_report(2)).unwrap();
        assert!(
            unprotect_rtcp(&mut us, &old_report).is_err(),
            "old SRTCP key gone with the old SRTP key"
        );
        let new_report = protect_rtcp(&mut rekeyed, &rtcp_sender_report(4)).unwrap();
        unprotect_rtcp(&mut us, &new_report).unwrap();
    }

    #[test]
    fn a_second_rekey_before_the_first_is_proven_falls_back_to_the_proven_key() {
        let (mut them, mut us) = wrapped_peer();
        let mut unused = other_material();
        unused.master_key = [0x17; 16];
        rekey_remote(&mut us, &unused);
        let still_old = protect(&mut them, &rtp::encode(0, 2, 0, 2, &[6; 20])).unwrap();
        unprotect(&mut us, &still_old).unwrap();
        rekey_remote(&mut us, &other_material());
        let late_old = protect(&mut them, &rtp::encode(0, 3, 0, 2, &[6; 20])).unwrap();
        unprotect(&mut us, &late_old).unwrap();
        let mut rekeyed = them.clone();
        rekeyed.local = SessionKeys::srtp(&other_material());
        let continued = protect(&mut rekeyed, &rtp::encode(0, 4, 0, 2, &[7; 20])).unwrap();
        assert_eq!(
            unprotect(&mut us, &continued).unwrap()[rtp::RTP_HEADER_SIZE..],
            [7; 20],
            "the carried counter followed the old-key packets"
        );
    }

    #[test]
    fn a_reused_key_cannot_rewind_the_replay_window() {
        let m = test_material();
        let (mut them, mut us) = (create_context(&m, &m), create_context(&m, &m));
        let sealed: Vec<_> = (100u16..200)
            .map(|seq| protect(&mut them, &rtp::encode(0, seq, 0, 2, &[1; 20])).unwrap())
            .collect();
        for packet in &sealed {
            unprotect(&mut us, packet).unwrap();
        }
        rekey_remote(&mut us, &m);
        assert!(unprotect(&mut us, &sealed[99]).is_err(), "replayed");
        assert!(unprotect(&mut us, &sealed[10]).is_err(), "too old");
        let report = protect_rtcp(&mut them, &rtcp_sender_report(2)).unwrap();
        unprotect_rtcp(&mut us, &report).unwrap();
        let mut fresh_them = create_context(&m, &m);
        rekey_remote(&mut us, &m);
        let replayed_report = protect_rtcp(&mut fresh_them, &rtcp_sender_report(2)).unwrap();
        assert!(
            unprotect_rtcp(&mut us, &replayed_report).is_err(),
            "SRTCP index 0 again"
        );
        rekey_remote(&mut us, &other_material());
        rekey_remote(&mut us, &m);
        assert!(us.previous.is_none(), "back on the proven key");
        assert!(unprotect(&mut us, &sealed[99]).is_err(), "still replayed");
    }

    #[test]
    fn old_key_packets_keep_the_carried_counter_moving_across_a_wrap() {
        let m = test_material();
        let (mut them, mut us) = (create_context(&m, &m), create_context(&m, &m));
        let first = protect(&mut them, &rtp::encode(0, 0xFFFE, 0, 2, &[1; 20])).unwrap();
        unprotect(&mut us, &first).unwrap();
        rekey_remote(&mut us, &other_material());
        for seq in [0xFFFFu16, 0, 1] {
            let old = protect(&mut them, &rtp::encode(0, seq, 0, 2, &[1; 20])).unwrap();
            unprotect(&mut us, &old).unwrap();
        }
        let mut rekeyed = them.clone();
        rekeyed.local = SessionKeys::srtp(&other_material());
        let new = protect(&mut rekeyed, &rtp::encode(0, 2, 0, 2, &[2; 20])).unwrap();
        unprotect(&mut us, &new).unwrap();
    }

    #[test]
    fn srtcp_keys_differ_from_srtp_keys() {
        let m = test_material();
        let srtp = SessionKeys::srtp(&m);
        let srtcp = SessionKeys::srtcp(&m);
        assert_ne!(srtp.cipher_key, srtcp.cipher_key);
        assert_ne!(srtp.auth_key, srtcp.auth_key);
        assert_ne!(srtp.salt, srtcp.salt);
    }

    #[test]
    fn srtcp_round_trip() {
        let (mut tx, mut rx) = pair();
        let rtcp = rtcp_sender_report(0xCAFE_BABE);
        let srtcp = protect_rtcp(&mut tx, &rtcp).unwrap();
        assert_eq!(
            srtcp.len(),
            rtcp.len() + SRTCP_INDEX_LEN + SRTP_AUTH_TAG_LEN
        );
        assert_eq!(srtcp[..8], rtcp[..8]);
        assert_ne!(srtcp[8..28], rtcp[8..28]);
        assert_eq!(unprotect_rtcp(&mut rx, &srtcp).unwrap(), rtcp);
    }

    #[test]
    fn srtcp_rejects_bad_tag() {
        let (mut tx, mut rx) = pair();
        let mut srtcp = protect_rtcp(&mut tx, &rtcp_sender_report(0xDEAD_C0DE)).unwrap();
        let last = srtcp.len() - 1;
        srtcp[last] ^= 0xFF;
        assert!(unprotect_rtcp(&mut rx, &srtcp).is_err());
    }

    #[test]
    fn srtcp_rejects_replayed_packet() {
        let (mut tx, mut rx) = pair();
        let srtcp = protect_rtcp(&mut tx, &rtcp_sender_report(9)).unwrap();
        unprotect_rtcp(&mut rx, &srtcp).unwrap();
        assert!(unprotect_rtcp(&mut rx, &srtcp).is_err());
    }

    #[test]
    fn srtcp_refuses_to_reuse_index_after_exhaustion() {
        let (mut tx, _) = pair();
        tx.local_srtcp_index = SRTCP_INDEX_MASK;
        protect_rtcp(&mut tx, &rtcp_sender_report(1)).unwrap();
        assert!(protect_rtcp(&mut tx, &rtcp_sender_report(1)).is_err());
    }
}
