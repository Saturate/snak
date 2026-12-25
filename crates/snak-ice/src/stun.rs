// Ported from ost (https://github.com/eisbaw/ost, src/calling/ice.rs and
// src/calling/turn.rs at 0892144), MIT licensed; ost's notice is in LICENSE-ost
// next to this crate's Cargo.toml.

//! STUN messages (RFC 5389) as ICE and TURN use them: building with
//! MESSAGE-INTEGRITY and FINGERPRINT, and parsing packets from the network
//! without trusting any length field in them.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use anyhow::{Context, Result, anyhow};
use hmac::{Hmac, Mac};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

/// Fixed value in every STUN header since RFC 5389.
pub const MAGIC_COOKIE: u32 = 0x2112_A442;
/// Type, length, magic cookie and transaction ID.
pub const HEADER_LEN: usize = 20;

const ATTR_HEADER_LEN: usize = 4;
const MESSAGE_INTEGRITY_LEN: usize = 20;
const FINGERPRINT_LEN: usize = 4;
const FINGERPRINT_XOR: u32 = 0x5354_554E;
const NON_STUN_BITS: u8 = 0xC0;
const FAMILY_IPV4: u8 = 0x01;
const FAMILY_IPV6: u8 = 0x02;
const IPV4_ADDRESS_VALUE_LEN: usize = 8;
const IPV6_ADDRESS_VALUE_LEN: usize = 20;
const ERROR_CLASS_MASK: u8 = 0x07;
const CLASS_BITS: u16 = 0x0110;
const ERROR_RESPONSE_CLASS: u16 = 0x0110;
const SUCCESS_RESPONSE_CLASS: u16 = 0x0100;

/// Message types used by ICE and TURN.
pub mod msg {
    pub const BINDING_REQUEST: u16 = 0x0001;
    pub const BINDING_RESPONSE: u16 = 0x0101;
    pub const BINDING_ERROR_RESPONSE: u16 = 0x0111;
    pub const ALLOCATE_REQUEST: u16 = 0x0003;
    pub const ALLOCATE_RESPONSE: u16 = 0x0103;
    pub const REFRESH_REQUEST: u16 = 0x0004;
    pub const REFRESH_RESPONSE: u16 = 0x0104;
    pub const SEND_INDICATION: u16 = 0x0016;
    pub const DATA_INDICATION: u16 = 0x0017;
    pub const CREATE_PERMISSION_REQUEST: u16 = 0x0008;
    pub const CREATE_PERMISSION_RESPONSE: u16 = 0x0108;
    pub const CHANNEL_BIND_REQUEST: u16 = 0x0009;
    pub const CHANNEL_BIND_RESPONSE: u16 = 0x0109;
}

/// Attribute types used by ICE and TURN.
pub mod attr {
    pub const MAPPED_ADDRESS: u16 = 0x0001;
    pub const USERNAME: u16 = 0x0006;
    pub const MESSAGE_INTEGRITY: u16 = 0x0008;
    pub const ERROR_CODE: u16 = 0x0009;
    pub const CHANNEL_NUMBER: u16 = 0x000C;
    pub const LIFETIME: u16 = 0x000D;
    pub const XOR_PEER_ADDRESS: u16 = 0x0012;
    pub const DATA: u16 = 0x0013;
    pub const REALM: u16 = 0x0014;
    pub const NONCE: u16 = 0x0015;
    pub const XOR_RELAYED_ADDRESS: u16 = 0x0016;
    pub const REQUESTED_TRANSPORT: u16 = 0x0019;
    pub const XOR_MAPPED_ADDRESS: u16 = 0x0020;
    pub const PRIORITY: u16 = 0x0024;
    pub const USE_CANDIDATE: u16 = 0x0025;
    pub const SOFTWARE: u16 = 0x8022;
    pub const FINGERPRINT: u16 = 0x8028;
    pub const ICE_CONTROLLED: u16 = 0x8029;
    pub const ICE_CONTROLLING: u16 = 0x802A;
}

/// 96-bit STUN transaction ID.
pub type TransactionId = [u8; 12];

/// A fresh transaction ID from the OS random source.
pub fn new_transaction_id() -> Result<TransactionId> {
    let mut id = [0u8; 12];
    getrandom::fill(&mut id).map_err(|e| anyhow!("OS random source failed: {e}"))?;
    Ok(id)
}

pub(crate) fn random_u64() -> Result<u64> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("OS random source failed: {e}"))?;
    Ok(u64::from_be_bytes(bytes))
}

/// The method of a message type, with the class bits cleared.
pub fn method(msg_type: u16) -> u16 {
    msg_type & !CLASS_BITS
}

/// Whether a message type is an error response.
pub fn is_error_response(msg_type: u16) -> bool {
    msg_type & CLASS_BITS == ERROR_RESPONSE_CLASS
}

/// Whether a message type is a success response.
pub fn is_success_response(msg_type: u16) -> bool {
    msg_type & CLASS_BITS == SUCCESS_RESPONSE_CLASS
}

/// Builds a STUN message, keeping the header length current.
pub struct MessageBuilder {
    buf: Vec<u8>,
}

impl MessageBuilder {
    pub fn new(msg_type: u16, transaction_id: &TransactionId) -> Self {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&msg_type.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes());
        buf.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
        buf.extend_from_slice(transaction_id);
        Self { buf }
    }

    /// Append an attribute, padded to a 4-byte boundary.
    pub fn attr(mut self, attr_type: u16, value: &[u8]) -> Result<Self> {
        let len = u16::try_from(value.len()).context("STUN attribute value too long")?;
        self.buf.extend_from_slice(&attr_type.to_be_bytes());
        self.buf.extend_from_slice(&len.to_be_bytes());
        self.buf.extend_from_slice(value);
        self.buf.resize(self.buf.len() + padding(value.len()), 0);
        self.set_body_len(self.buf.len() - HEADER_LEN)?;
        Ok(self)
    }

    /// The finished message without integrity or fingerprint.
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }

    /// Append MESSAGE-INTEGRITY keyed with `key`.
    pub fn with_integrity(mut self, key: &[u8]) -> Result<Self> {
        self.set_body_len(self.buf.len() - HEADER_LEN + ATTR_HEADER_LEN + MESSAGE_INTEGRITY_LEN)?;
        let mac = hmac_sha1(key, &self.buf)?;
        self.attr(attr::MESSAGE_INTEGRITY, &mac)
    }

    /// Append FINGERPRINT and finish.
    pub fn with_fingerprint(mut self) -> Result<Vec<u8>> {
        self.set_body_len(self.buf.len() - HEADER_LEN + ATTR_HEADER_LEN + FINGERPRINT_LEN)?;
        let fingerprint = crc32(&self.buf) ^ FINGERPRINT_XOR;
        Ok(self
            .attr(attr::FINGERPRINT, &fingerprint.to_be_bytes())?
            .finish())
    }

    /// Append MESSAGE-INTEGRITY and FINGERPRINT and finish.
    pub fn with_integrity_and_fingerprint(self, key: &[u8]) -> Result<Vec<u8>> {
        self.with_integrity(key)?.with_fingerprint()
    }

    fn set_body_len(&mut self, len: usize) -> Result<()> {
        let len = u16::try_from(len).context("STUN message too long")?;
        self.buf[2..4].copy_from_slice(&len.to_be_bytes());
        Ok(())
    }
}

fn padding(len: usize) -> usize {
    (4 - len % 4) % 4
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> Result<[u8; MESSAGE_INTEGRITY_LEN]> {
    let mut mac =
        HmacSha1::new_from_slice(key).map_err(|_| anyhow!("HMAC-SHA1 rejected the key"))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().into())
}

/// A STUN message read from the network. Only the bytes the header's
/// length covers are kept; anything past them is ignored.
#[derive(Debug, Clone, Copy)]
pub struct Message<'a> {
    msg_type: u16,
    transaction_id: TransactionId,
    bytes: &'a [u8],
}

impl<'a> Message<'a> {
    /// `None` unless `data` starts with a well-formed STUN header whose
    /// length fits inside `data`.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let header = data.get(..HEADER_LEN)?;
        if header[0] & NON_STUN_BITS != 0 {
            return None;
        }
        if u32::from_be_bytes([header[4], header[5], header[6], header[7]]) != MAGIC_COOKIE {
            return None;
        }
        let body_len = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if body_len % 4 != 0 {
            return None;
        }
        let bytes = data.get(..HEADER_LEN + body_len)?;
        let transaction_id = header[8..HEADER_LEN].try_into().ok()?;
        Some(Self {
            msg_type: u16::from_be_bytes([header[0], header[1]]),
            transaction_id,
            bytes,
        })
    }

    pub fn msg_type(&self) -> u16 {
        self.msg_type
    }

    pub fn transaction_id(&self) -> &TransactionId {
        &self.transaction_id
    }

    /// Attributes in order. Stops at the first malformed one, and after
    /// MESSAGE-INTEGRITY yields only FINGERPRINT (RFC 5389 15.4).
    pub fn attrs(&self) -> Attrs<'a> {
        Attrs {
            bytes: self.bytes,
            pos: HEADER_LEN,
            after_integrity: false,
        }
    }

    /// The first attribute of a type.
    pub fn attr(&self, attr_type: u16) -> Option<&'a [u8]> {
        self.attrs()
            .find(|a| a.attr_type == attr_type)
            .map(|a| a.value)
    }

    /// Check MESSAGE-INTEGRITY with `key`, in constant time. False when the
    /// attribute is missing.
    pub fn verify_integrity(&self, key: &[u8]) -> bool {
        let Some(mi) = self
            .attrs()
            .find(|a| a.attr_type == attr::MESSAGE_INTEGRITY)
        else {
            return false;
        };
        if mi.value.len() != MESSAGE_INTEGRITY_LEN {
            return false;
        }
        let Ok(covered_len) =
            u16::try_from(mi.offset - HEADER_LEN + ATTR_HEADER_LEN + MESSAGE_INTEGRITY_LEN)
        else {
            return false;
        };
        let mut covered = self.bytes[..mi.offset].to_vec();
        covered[2..4].copy_from_slice(&covered_len.to_be_bytes());
        let Ok(mut mac) = HmacSha1::new_from_slice(key) else {
            return false;
        };
        mac.update(&covered);
        mac.verify_slice(mi.value).is_ok()
    }

    /// Whether the message ends in a FINGERPRINT that matches.
    pub fn verify_fingerprint(&self) -> bool {
        let Some(last) = self.attrs().last() else {
            return false;
        };
        let Ok(value) = <[u8; FINGERPRINT_LEN]>::try_from(last.value) else {
            return false;
        };
        last.attr_type == attr::FINGERPRINT
            && last.offset + ATTR_HEADER_LEN + FINGERPRINT_LEN == self.bytes.len()
            && crc32(&self.bytes[..last.offset]) ^ FINGERPRINT_XOR == u32::from_be_bytes(value)
    }
}

/// One attribute of a [`Message`].
#[derive(Debug, Clone, Copy)]
pub struct Attr<'a> {
    pub attr_type: u16,
    pub value: &'a [u8],
    offset: usize,
}

/// Iterator over a [`Message`]'s attributes.
pub struct Attrs<'a> {
    bytes: &'a [u8],
    pos: usize,
    after_integrity: bool,
}

impl<'a> Iterator for Attrs<'a> {
    type Item = Attr<'a>;

    fn next(&mut self) -> Option<Attr<'a>> {
        loop {
            let offset = self.pos;
            let Some(header) = self.bytes.get(offset..offset + ATTR_HEADER_LEN) else {
                self.pos = self.bytes.len();
                return None;
            };
            let attr_type = u16::from_be_bytes([header[0], header[1]]);
            let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
            let start = offset + ATTR_HEADER_LEN;
            let Some(value) = self.bytes.get(start..start + len) else {
                self.pos = self.bytes.len();
                return None;
            };
            self.pos = start + len + padding(len);
            if self.after_integrity && attr_type != attr::FINGERPRINT {
                continue;
            }
            if attr_type == attr::MESSAGE_INTEGRITY {
                self.after_integrity = true;
            }
            return Some(Attr {
                attr_type,
                value,
                offset,
            });
        }
    }
}

fn xor_key(transaction_id: &TransactionId) -> [u8; 16] {
    let mut key = [0u8; 16];
    key[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    key[4..].copy_from_slice(transaction_id);
    key
}

fn xor_port(port: u16) -> u16 {
    port ^ (MAGIC_COOKIE >> 16) as u16
}

/// Encode an address as an XOR-MAPPED-ADDRESS style value.
pub fn encode_xor_address(addr: SocketAddr, transaction_id: &TransactionId) -> Vec<u8> {
    let key = xor_key(transaction_id);
    let mut value = vec![0];
    match addr.ip() {
        IpAddr::V4(ip) => {
            value.push(FAMILY_IPV4);
            value.extend_from_slice(&xor_port(addr.port()).to_be_bytes());
            value.extend(ip.octets().iter().zip(&key).map(|(b, k)| b ^ k));
        }
        IpAddr::V6(ip) => {
            value.push(FAMILY_IPV6);
            value.extend_from_slice(&xor_port(addr.port()).to_be_bytes());
            value.extend(ip.octets().iter().zip(&key).map(|(b, k)| b ^ k));
        }
    }
    value
}

/// Decode an XOR-MAPPED-ADDRESS style value.
pub fn decode_xor_address(value: &[u8], transaction_id: &TransactionId) -> Option<SocketAddr> {
    let addr = decode_address(value)?;
    let key = xor_key(transaction_id);
    let port = xor_port(addr.port());
    let ip = match addr.ip() {
        IpAddr::V4(ip) => {
            let mut octets = ip.octets();
            octets.iter_mut().zip(&key).for_each(|(b, k)| *b ^= k);
            IpAddr::V4(Ipv4Addr::from(octets))
        }
        IpAddr::V6(ip) => {
            let mut octets = ip.octets();
            octets.iter_mut().zip(&key).for_each(|(b, k)| *b ^= k);
            IpAddr::V6(Ipv6Addr::from(octets))
        }
    };
    Some(SocketAddr::new(ip, port))
}

/// Decode a plain MAPPED-ADDRESS value.
pub fn decode_address(value: &[u8]) -> Option<SocketAddr> {
    let family = *value.get(1)?;
    let port = u16::from_be_bytes([*value.get(2)?, *value.get(3)?]);
    let ip = match (family, value.len()) {
        (FAMILY_IPV4, IPV4_ADDRESS_VALUE_LEN) => {
            let octets: [u8; 4] = value[4..8].try_into().ok()?;
            IpAddr::V4(Ipv4Addr::from(octets))
        }
        (FAMILY_IPV6, IPV6_ADDRESS_VALUE_LEN) => {
            let octets: [u8; 16] = value[4..20].try_into().ok()?;
            IpAddr::V6(Ipv6Addr::from(octets))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// Encode an ERROR-CODE value (RFC 8489 14.8).
pub fn encode_error_code(code: u16, reason: &str) -> Vec<u8> {
    let mut value = vec![
        0,
        0,
        (code / 100) as u8 & ERROR_CLASS_MASK,
        (code % 100) as u8,
    ];
    value.extend_from_slice(reason.as_bytes());
    value
}

/// Decode an ERROR-CODE value into its number and reason phrase.
pub fn decode_error_code(value: &[u8]) -> Option<(u16, String)> {
    let class = u16::from(*value.get(2)? & ERROR_CLASS_MASK);
    let number = u16::from(*value.get(3)?);
    let reason = String::from_utf8_lossy(value.get(4..).unwrap_or_default()).into_owned();
    Some((class * 100 + number, reason))
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut crc = i;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i as usize] = crc;
        i += 1;
    }
    table
};

/// CRC-32 (IEEE 802.3), as FINGERPRINT needs.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize];
    }
    crc ^ 0xFFFF_FFFF
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    const RFC5769_PASSWORD: &[u8] = b"VOkJxbRl1RmTxUk/WvJxBt";

    fn rfc5769_request() -> Vec<u8> {
        hex("00010058 2112a442 b7e7a701 bc34d686 fa87dfae
             80220010 5354554e 20746573 7420636c 69656e74
             00240004 6e0001ff
             80290008 932ff9b1 51263b36
             00060009 6576746a 3a683676 59202020
             00080014 9aeaa70c bfd8cb56 781ef2b5 b2d3f249 c1b571a2
             80280004 e57a3bcf")
    }

    fn rfc5769_ipv4_response() -> Vec<u8> {
        hex("0101003c 2112a442 b7e7a701 bc34d686 fa87dfae
             8022000b 74657374 20766563 746f7220
             00200008 0001a147 e112a643
             00080014 2b91f599 fd9e90c3 8c7489f9 2af9ba53 f06be7d7
             80280004 c07d4c96")
    }

    fn rfc5769_ipv6_response() -> Vec<u8> {
        hex("01010048 2112a442 b7e7a701 bc34d686 fa87dfae
             8022000b 74657374 20766563 746f7220
             00200014 0002a147 0113a9fa a5d3f179 bc25f4b5 bed2b9d9
             00080014 a382954e 4be67bf1 1784c97c 8292c275 bfe3ed41
             80280004 c8fb0b4c")
    }

    #[test]
    fn rfc5769_request_integrity_and_fingerprint_verify() {
        let data = rfc5769_request();
        let m = Message::parse(&data).unwrap();
        assert_eq!(m.msg_type(), msg::BINDING_REQUEST);
        assert!(m.verify_integrity(RFC5769_PASSWORD));
        assert!(!m.verify_integrity(b"wrong"));
        assert!(m.verify_fingerprint());
        assert_eq!(m.attr(attr::USERNAME), Some(&b"evtj:h6vY"[..]));
        assert_eq!(m.attr(attr::PRIORITY), Some(&hex("6e0001ff")[..]));
    }

    #[test]
    fn rfc5769_ipv4_response_decodes_mapped_address() {
        let data = rfc5769_ipv4_response();
        let m = Message::parse(&data).unwrap();
        assert!(m.verify_integrity(RFC5769_PASSWORD));
        assert!(m.verify_fingerprint());
        let addr = decode_xor_address(
            m.attr(attr::XOR_MAPPED_ADDRESS).unwrap(),
            m.transaction_id(),
        );
        assert_eq!(addr, Some("192.0.2.1:32853".parse().unwrap()));
    }

    #[test]
    fn rfc5769_ipv6_response_decodes_mapped_address() {
        let data = rfc5769_ipv6_response();
        let m = Message::parse(&data).unwrap();
        assert!(m.verify_integrity(RFC5769_PASSWORD));
        assert!(m.verify_fingerprint());
        let addr = decode_xor_address(
            m.attr(attr::XOR_MAPPED_ADDRESS).unwrap(),
            m.transaction_id(),
        );
        assert_eq!(
            addr,
            Some(
                "[2001:db8:1234:5678:11:2233:4455:6677]:32853"
                    .parse()
                    .unwrap()
            )
        );
    }

    #[test]
    fn builder_output_verifies_and_matches_rfc5769_attributes() {
        let original = rfc5769_ipv4_response();
        let m = Message::parse(&original).unwrap();
        let built = MessageBuilder::new(msg::BINDING_RESPONSE, m.transaction_id())
            .attr(attr::SOFTWARE, b"test vector")
            .unwrap()
            .attr(
                attr::XOR_MAPPED_ADDRESS,
                &encode_xor_address("192.0.2.1:32853".parse().unwrap(), m.transaction_id()),
            )
            .unwrap()
            .with_integrity_and_fingerprint(RFC5769_PASSWORD)
            .unwrap();
        assert_eq!(built.len(), original.len());
        let b = Message::parse(&built).unwrap();
        assert!(b.verify_integrity(RFC5769_PASSWORD));
        assert!(b.verify_fingerprint());
        assert_eq!(
            b.attr(attr::XOR_MAPPED_ADDRESS),
            m.attr(attr::XOR_MAPPED_ADDRESS)
        );
        assert_eq!(b.attr(attr::SOFTWARE), m.attr(attr::SOFTWARE));
    }

    #[test]
    fn crc32_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn attributes_after_integrity_are_ignored_except_fingerprint() {
        let txn = [7u8; 12];
        let mut data = MessageBuilder::new(msg::BINDING_REQUEST, &txn)
            .with_integrity(b"key")
            .unwrap()
            .finish();
        data.extend_from_slice(&attr::USERNAME.to_be_bytes());
        data.extend_from_slice(&4u16.to_be_bytes());
        data.extend_from_slice(b"evil");
        let body_len = (data.len() - HEADER_LEN) as u16;
        data[2..4].copy_from_slice(&body_len.to_be_bytes());
        let m = Message::parse(&data).unwrap();
        assert_eq!(m.attr(attr::USERNAME), None);
    }

    #[test]
    fn rejects_length_past_buffer_and_non_stun_bytes() {
        let mut data = rfc5769_request();
        data[3] = 0xFC;
        assert!(Message::parse(&data).is_none());
        let mut rtp_like = rfc5769_request();
        rtp_like[0] = 0x80;
        assert!(Message::parse(&rtp_like).is_none());
    }

    #[test]
    fn hostile_attribute_length_stops_iteration() {
        let mut data = rfc5769_request();
        data[HEADER_LEN + 2] = 0xFF;
        data[HEADER_LEN + 3] = 0xFF;
        let m = Message::parse(&data).unwrap();
        assert_eq!(m.attrs().count(), 0);
        assert!(!m.verify_integrity(RFC5769_PASSWORD));
        assert!(!m.verify_fingerprint());
    }

    #[test]
    fn truncated_and_garbage_packets_never_panic() {
        let mut seed = 0x1234_5678_u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let samples = [
            rfc5769_request(),
            rfc5769_ipv4_response(),
            rfc5769_ipv6_response(),
        ];
        for sample in &samples {
            for cut in 0..=sample.len() {
                exercise(&sample[..cut]);
            }
            for _ in 0..2000 {
                let mut mutated = sample.clone();
                let i = next() as usize % mutated.len();
                mutated[i] = next() as u8;
                exercise(&mutated);
            }
        }
        for len in 0..200 {
            let mut garbage: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if garbage.len() >= 8 {
                garbage[0] &= 0x3F;
                garbage[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
            }
            exercise(&garbage);
        }
    }

    fn exercise(data: &[u8]) {
        let txn = [0u8; 12];
        decode_address(data);
        decode_xor_address(data, &txn);
        decode_error_code(data);
        if let Some(m) = Message::parse(data) {
            for a in m.attrs() {
                decode_xor_address(a.value, m.transaction_id());
                decode_error_code(a.value);
            }
            m.verify_integrity(RFC5769_PASSWORD);
            m.verify_fingerprint();
        }
    }

    #[test]
    fn xor_address_round_trips_both_families() {
        let txn = [0x01u8; 12];
        for addr in ["192.168.1.100:12345", "[2001:db8::1]:443"] {
            let addr: SocketAddr = addr.parse().unwrap();
            assert_eq!(
                decode_xor_address(&encode_xor_address(addr, &txn), &txn),
                Some(addr)
            );
        }
    }

    #[test]
    fn error_code_decodes_class_and_number() {
        assert_eq!(
            decode_error_code(&[0, 0, 4, 1, b'U', b'n']),
            Some((401, "Un".to_string()))
        );
        assert_eq!(decode_error_code(&[0, 0, 4]), None);
    }
}
