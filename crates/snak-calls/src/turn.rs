// Ported from ost (https://github.com/eisbaw/ost, src/calling/turn.rs at 0892144
// with eisbaw/ost#51), MIT licensed; ost's notice is in LICENSE-ost next to
// this crate's Cargo.toml.

//! TURN client over UDP (RFC 5766) with long-term credentials: Allocate,
//! Refresh, CreatePermission, ChannelBind, and relayed data both ways.
//!
//! Fetching the credentials needs a Teams token, so it lives with the
//! signalling in `snak-teams`; this module takes a [`RelayConfig`].

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use md5::{Digest, Md5};
use tokio::net::UdpSocket;

use crate::ice::{CandidateType, IceCandidate, Transport, compute_priority};
use crate::stun::{self, Message, MessageBuilder, TransactionId, attr, msg};

const TRANSPORT_UDP: u8 = 17;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_TURN_PORT: u16 = 3478;
const DEFAULT_LIFETIME_SECS: u32 = 600;
const UNAUTHORIZED: u16 = 401;
const STALE_NONCE: u16 = 438;
const CHANNEL_NUMBERS: std::ops::RangeInclusive<u16> = 0x4000..=0x7FFE;
const CHANNEL_DATA_HEADER_LEN: usize = 4;
const CHANNEL_DATA_FIRST_BITS: u8 = 0xC0;
const RESPONSE_BUFFER_LEN: usize = 2048;
const DATA_BUFFER_LEN: usize = 4096;
const RELAY_LOCAL_PREFERENCE: u16 = 1;
const RTP_COMPONENT: u8 = 1;

/// One TURN server from the relay configuration.
#[derive(Debug, Clone)]
pub struct TurnServer {
    pub host: String,
    pub port: u16,
    pub transport: TurnTransport,
}

/// How to reach a TURN server. Only UDP is implemented.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnTransport {
    Udp,
    Tcp,
    Tls,
}

/// TURN servers and the long-term credential for them.
#[derive(Clone)]
pub struct RelayConfig {
    pub servers: Vec<TurnServer>,
    pub username: String,
    pub credential: String,
    /// Seconds the credential stays valid.
    pub ttl: u32,
}

impl std::fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayConfig")
            .field("servers", &self.servers)
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

/// Parse `turn:host[:port][?transport=udp|tcp|tls]` or `turns:host[:port]`.
pub fn parse_turn_url(url: &str) -> Option<TurnServer> {
    let (default_transport, rest) = if let Some(rest) = url.strip_prefix("turns:") {
        (TurnTransport::Tls, rest)
    } else {
        (TurnTransport::Udp, url.strip_prefix("turn:")?)
    };
    let (host_port, query) = rest.split_once('?').unwrap_or((rest, ""));
    let transport = match query
        .split('&')
        .find_map(|kv| kv.strip_prefix("transport="))
    {
        Some("tcp") => TurnTransport::Tcp,
        Some("tls") => TurnTransport::Tls,
        Some("udp") => TurnTransport::Udp,
        Some(_) => return None,
        None => default_transport,
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (host_port, DEFAULT_TURN_PORT),
    };
    if host.is_empty() {
        return None;
    }
    Some(TurnServer {
        host: host.to_string(),
        port,
        transport,
    })
}

/// RFC 5389 15.4 long-term key: MD5(username ":" realm ":" password).
/// The password is used as given, without SASLprep.
fn long_term_key(username: &str, realm: &str, password: &str) -> [u8; 16] {
    Md5::digest(format!("{username}:{realm}:{password}")).into()
}

#[derive(Debug)]
enum TurnResponse {
    Allocated {
        relay_addr: SocketAddr,
        lifetime: u32,
    },
    Refreshed {
        lifetime: u32,
    },
    Success,
    Error {
        code: u16,
        reason: String,
        realm: Option<String>,
        nonce: Option<String>,
    },
}

fn parse_turn_response(m: &Message<'_>) -> Result<TurnResponse> {
    let msg_type = m.msg_type();
    let txn = m.transaction_id();
    if stun::is_error_response(msg_type) {
        let (code, reason) = m
            .attr(attr::ERROR_CODE)
            .and_then(stun::decode_error_code)
            .unwrap_or((0, String::new()));
        let text = |t| m.attr(t).map(|v| String::from_utf8_lossy(v).into_owned());
        return Ok(TurnResponse::Error {
            code,
            reason,
            realm: text(attr::REALM),
            nonce: text(attr::NONCE),
        });
    }
    let lifetime = m
        .attr(attr::LIFETIME)
        .and_then(|v| <[u8; 4]>::try_from(v).ok())
        .map(u32::from_be_bytes);
    match msg_type {
        msg::ALLOCATE_RESPONSE => {
            let relay_addr = m
                .attr(attr::XOR_RELAYED_ADDRESS)
                .and_then(|v| stun::decode_xor_address(v, txn))
                .context("Allocate response has no XOR-RELAYED-ADDRESS")?;
            Ok(TurnResponse::Allocated {
                relay_addr,
                lifetime: lifetime.unwrap_or(DEFAULT_LIFETIME_SECS),
            })
        }
        msg::REFRESH_RESPONSE => Ok(TurnResponse::Refreshed {
            lifetime: lifetime.unwrap_or(DEFAULT_LIFETIME_SECS),
        }),
        msg::CREATE_PERMISSION_RESPONSE | msg::CHANNEL_BIND_RESPONSE => Ok(TurnResponse::Success),
        other => bail!("unexpected TURN response type 0x{other:04x}"),
    }
}

/// A TURN allocation on one UDP socket.
pub struct TurnClient {
    socket: UdpSocket,
    server_addr: SocketAddr,
    username: String,
    credential: String,
    realm: Option<String>,
    nonce: Option<String>,
    relay_addr: Option<SocketAddr>,
    lifetime: u32,
    channels: HashMap<u16, SocketAddr>,
}

impl std::fmt::Debug for TurnClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnClient")
            .field("server_addr", &self.server_addr)
            .field("relay_addr", &self.relay_addr)
            .field("lifetime", &self.lifetime)
            .finish_non_exhaustive()
    }
}

impl TurnClient {
    /// Resolve the server and bind a local UDP socket for it.
    pub async fn new(server: &TurnServer, username: &str, credential: &str) -> Result<Self> {
        if server.transport != TurnTransport::Udp {
            bail!("only UDP TURN servers are supported");
        }
        let server_addr = tokio::net::lookup_host((server.host.as_str(), server.port))
            .await
            .context("failed to resolve TURN server")?
            .next()
            .context("TURN server has no address")?;
        let bind_addr: SocketAddr = if server_addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        }
        .parse()
        .context("bind address")?;
        let socket = UdpSocket::bind(bind_addr)
            .await
            .context("failed to bind TURN client socket")?;
        Ok(Self::with_socket(socket, server_addr, username, credential))
    }

    fn with_socket(
        socket: UdpSocket,
        server_addr: SocketAddr,
        username: &str,
        credential: &str,
    ) -> Self {
        Self {
            socket,
            server_addr,
            username: username.to_string(),
            credential: credential.to_string(),
            realm: None,
            nonce: None,
            relay_addr: None,
            lifetime: DEFAULT_LIFETIME_SECS,
            channels: HashMap::new(),
        }
    }

    /// The local address of the socket talking to the server.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.socket
            .local_addr()
            .context("TURN socket has no local address")
    }

    /// The relayed address, once allocated.
    pub fn relay_addr(&self) -> Option<SocketAddr> {
        self.relay_addr
    }

    /// Seconds the allocation lasts from the last Allocate or Refresh.
    pub fn lifetime(&self) -> u32 {
        self.lifetime
    }

    /// Allocate a relayed address (RFC 5766 6). The first request goes
    /// unauthenticated to learn the realm and nonce from the 401.
    pub async fn allocate(&mut self) -> Result<SocketAddr> {
        let txn = stun::new_transaction_id()?;
        let probe = allocate_request(&txn)?.finish();
        self.socket
            .send_to(&probe, self.server_addr)
            .await
            .context("TURN allocate send failed")?;
        match self
            .recv_response(&txn, msg::ALLOCATE_REQUEST, None)
            .await?
        {
            TurnResponse::Allocated {
                relay_addr,
                lifetime,
            } => return Ok(self.allocated(relay_addr, lifetime)),
            TurnResponse::Error {
                code: UNAUTHORIZED,
                realm: Some(realm),
                nonce: Some(nonce),
                ..
            } => {
                self.realm = Some(realm);
                self.nonce = Some(nonce);
            }
            TurnResponse::Error { code, reason, .. } => {
                bail!("TURN allocate rejected: {code} {reason}")
            }
            other => bail!("unexpected TURN response to allocate: {other:?}"),
        }

        match self
            .authenticated(msg::ALLOCATE_REQUEST, |b, _| {
                b.attr(attr::REQUESTED_TRANSPORT, &[TRANSPORT_UDP, 0, 0, 0])
            })
            .await?
        {
            TurnResponse::Allocated {
                relay_addr,
                lifetime,
            } => Ok(self.allocated(relay_addr, lifetime)),
            TurnResponse::Error { code, reason, .. } => {
                bail!("TURN allocate failed: {code} {reason}")
            }
            other => bail!("unexpected TURN response to allocate: {other:?}"),
        }
    }

    fn allocated(&mut self, relay_addr: SocketAddr, lifetime: u32) -> SocketAddr {
        self.relay_addr = Some(relay_addr);
        self.lifetime = lifetime;
        relay_addr
    }

    /// Extend the allocation (RFC 5766 7). Call well before
    /// [`lifetime`](Self::lifetime) runs out; 0 releases it.
    pub async fn refresh(&mut self, lifetime: u32) -> Result<u32> {
        match self
            .authenticated(msg::REFRESH_REQUEST, |b, _| {
                b.attr(attr::LIFETIME, &lifetime.to_be_bytes())
            })
            .await?
        {
            TurnResponse::Refreshed { lifetime } => {
                self.lifetime = lifetime;
                Ok(lifetime)
            }
            TurnResponse::Error { code, reason, .. } => {
                bail!("TURN refresh failed: {code} {reason}")
            }
            other => bail!("unexpected TURN response to refresh: {other:?}"),
        }
    }

    /// Let `peer_addr` send to our relayed address (RFC 5766 9). Lasts five
    /// minutes; repeat to keep it.
    pub async fn create_permission(&mut self, peer_addr: SocketAddr) -> Result<()> {
        match self
            .authenticated(msg::CREATE_PERMISSION_REQUEST, |b, txn| {
                b.attr(
                    attr::XOR_PEER_ADDRESS,
                    &stun::encode_xor_address(peer_addr, txn),
                )
            })
            .await?
        {
            TurnResponse::Success => Ok(()),
            TurnResponse::Error { code, reason, .. } => {
                bail!("TURN CreatePermission failed: {code} {reason}")
            }
            other => bail!("unexpected TURN response to CreatePermission: {other:?}"),
        }
    }

    /// Bind a channel to `peer_addr` for 4-byte ChannelData framing
    /// (RFC 5766 11). Lasts ten minutes; repeat to keep it.
    pub async fn channel_bind(&mut self, peer_addr: SocketAddr, channel: u16) -> Result<()> {
        if !CHANNEL_NUMBERS.contains(&channel) {
            bail!("TURN channel number must be in 0x4000..=0x7FFE");
        }
        match self
            .authenticated(msg::CHANNEL_BIND_REQUEST, |b, txn| {
                let mut number = [0u8; 4];
                number[..2].copy_from_slice(&channel.to_be_bytes());
                b.attr(attr::CHANNEL_NUMBER, &number)?.attr(
                    attr::XOR_PEER_ADDRESS,
                    &stun::encode_xor_address(peer_addr, txn),
                )
            })
            .await?
        {
            TurnResponse::Success => {
                self.channels.insert(channel, peer_addr);
                Ok(())
            }
            TurnResponse::Error { code, reason, .. } => {
                bail!("TURN ChannelBind failed: {code} {reason}")
            }
            other => bail!("unexpected TURN response to ChannelBind: {other:?}"),
        }
    }

    /// Relay `data` to `peer_addr` in a Send indication (RFC 5766 10).
    pub async fn send_indication(&self, peer_addr: SocketAddr, data: &[u8]) -> Result<()> {
        let txn = stun::new_transaction_id()?;
        let message = MessageBuilder::new(msg::SEND_INDICATION, &txn)
            .attr(
                attr::XOR_PEER_ADDRESS,
                &stun::encode_xor_address(peer_addr, &txn),
            )?
            .attr(attr::DATA, data)?
            .finish();
        self.socket
            .send_to(&message, self.server_addr)
            .await
            .context("TURN send indication failed")?;
        Ok(())
    }

    /// Relay `data` on a bound channel (RFC 5766 11.4).
    pub async fn send_channel_data(&self, channel: u16, data: &[u8]) -> Result<()> {
        if !self.channels.contains_key(&channel) {
            bail!("TURN channel 0x{channel:04x} is not bound");
        }
        let len = u16::try_from(data.len()).context("ChannelData too long")?;
        let mut frame = Vec::with_capacity(CHANNEL_DATA_HEADER_LEN + data.len());
        frame.extend_from_slice(&channel.to_be_bytes());
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(data);
        self.socket
            .send_to(&frame, self.server_addr)
            .await
            .context("TURN channel data send failed")?;
        Ok(())
    }

    /// Wait up to `timeout` for relayed data. Returns the peer and payload
    /// for a Data indication or ChannelData on a bound channel; `None` on
    /// timeout or for anything else, including datagrams not from the
    /// server.
    pub async fn recv_data(&self, timeout: Duration) -> Result<Option<(SocketAddr, Vec<u8>)>> {
        let mut buf = vec![0u8; DATA_BUFFER_LEN];
        let (len, from) = match tokio::time::timeout(timeout, self.socket.recv_from(&mut buf)).await
        {
            Ok(received) => received.context("TURN recv failed")?,
            Err(_) => return Ok(None),
        };
        if from != self.server_addr {
            return Ok(None);
        }
        Ok(self.relayed_payload(&buf[..len]))
    }

    fn relayed_payload(&self, data: &[u8]) -> Option<(SocketAddr, Vec<u8>)> {
        if is_channel_data(data) {
            let channel = u16::from_be_bytes([data[0], data[1]]);
            let len = usize::from(u16::from_be_bytes([data[2], data[3]]));
            let payload = data.get(CHANNEL_DATA_HEADER_LEN..CHANNEL_DATA_HEADER_LEN + len)?;
            let peer = self.channels.get(&channel)?;
            return Some((*peer, payload.to_vec()));
        }
        let m = Message::parse(data)?;
        if m.msg_type() != msg::DATA_INDICATION {
            return None;
        }
        let peer = stun::decode_xor_address(m.attr(attr::XOR_PEER_ADDRESS)?, m.transaction_id())?;
        Some((peer, m.attr(attr::DATA)?.to_vec()))
    }

    /// Send an authenticated request built by `add_attrs`, retrying once
    /// with the new nonce on 438 Stale Nonce.
    async fn authenticated(
        &mut self,
        request_type: u16,
        add_attrs: impl Fn(MessageBuilder, &TransactionId) -> Result<MessageBuilder>,
    ) -> Result<TurnResponse> {
        let realm = self
            .realm
            .clone()
            .context("TURN request before allocate learned the realm")?;
        let key = long_term_key(&self.username, &realm, &self.credential);
        for _ in 0..2 {
            let nonce = self.nonce.clone().context("TURN server gave no nonce")?;
            let txn = stun::new_transaction_id()?;
            let message = add_attrs(MessageBuilder::new(request_type, &txn), &txn)?
                .attr(attr::USERNAME, self.username.as_bytes())?
                .attr(attr::REALM, realm.as_bytes())?
                .attr(attr::NONCE, nonce.as_bytes())?
                .with_integrity_and_fingerprint(&key)?;
            self.socket
                .send_to(&message, self.server_addr)
                .await
                .context("TURN request send failed")?;
            match self.recv_response(&txn, request_type, Some(&key)).await? {
                TurnResponse::Error {
                    code: STALE_NONCE,
                    nonce: Some(fresh),
                    ..
                } => self.nonce = Some(fresh),
                response => return Ok(response),
            }
        }
        bail!("TURN server kept answering 438 Stale Nonce")
    }

    /// Wait for the server's response to `txn`. Datagrams from elsewhere,
    /// for other transactions or methods, or with a MESSAGE-INTEGRITY that
    /// doesn't match `key`, are dropped.
    async fn recv_response(
        &self,
        txn: &TransactionId,
        request_type: u16,
        key: Option<&[u8; 16]>,
    ) -> Result<TurnResponse> {
        let mut buf = [0u8; RESPONSE_BUFFER_LEN];
        let deadline = tokio::time::Instant::now() + RESPONSE_TIMEOUT;
        loop {
            let (len, from) = tokio::time::timeout_at(deadline, self.socket.recv_from(&mut buf))
                .await
                .map_err(|_| anyhow::anyhow!("TURN response timeout"))?
                .context("TURN recv failed")?;
            if from != self.server_addr {
                continue;
            }
            let Some(m) = Message::parse(&buf[..len]) else {
                continue;
            };
            if m.transaction_id() != txn
                || stun::method(m.msg_type()) != stun::method(request_type)
                || !(stun::is_success_response(m.msg_type())
                    || stun::is_error_response(m.msg_type()))
            {
                continue;
            }
            if let Some(key) = key
                && m.attr(attr::MESSAGE_INTEGRITY).is_some()
                && !m.verify_integrity(key)
            {
                continue;
            }
            return parse_turn_response(&m);
        }
    }
}

fn allocate_request(txn: &TransactionId) -> Result<MessageBuilder> {
    MessageBuilder::new(msg::ALLOCATE_REQUEST, txn)
        .attr(attr::REQUESTED_TRANSPORT, &[TRANSPORT_UDP, 0, 0, 0])
}

/// Allocate on the first UDP server in `relay_config` and describe the
/// relayed address as an ICE candidate.
pub async fn gather_relay_candidate(
    relay_config: &RelayConfig,
) -> Result<(IceCandidate, TurnClient)> {
    let server = relay_config
        .servers
        .iter()
        .find(|s| s.transport == TurnTransport::Udp)
        .context("relay config has no UDP TURN server")?;
    let mut client =
        TurnClient::new(server, &relay_config.username, &relay_config.credential).await?;
    let relay_addr = client.allocate().await?;
    let local_addr = client.local_addr()?;
    let candidate = IceCandidate {
        foundation: "3".into(),
        component: RTP_COMPONENT,
        transport: Transport::Udp,
        priority: compute_priority(CandidateType::Relay, RELAY_LOCAL_PREFERENCE, RTP_COMPONENT),
        address: relay_addr.ip().to_string(),
        port: relay_addr.port(),
        candidate_type: CandidateType::Relay,
        raddr: Some(local_addr.ip().to_string()),
        rport: Some(local_addr.port()),
    };
    Ok((candidate, client))
}

/// Whether a datagram is a Data or Send indication.
pub fn is_turn_data_message(data: &[u8]) -> bool {
    Message::parse(data)
        .is_some_and(|m| matches!(m.msg_type(), msg::DATA_INDICATION | msg::SEND_INDICATION))
}

/// Whether a datagram is ChannelData (first two bits 01).
pub fn is_channel_data(data: &[u8]) -> bool {
    data.len() >= CHANNEL_DATA_HEADER_LEN && data[0] & CHANNEL_DATA_FIRST_BITS == 0x40
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stun::tests::hex;

    #[test]
    fn parses_turn_urls() {
        let udp = parse_turn_url("turn:example.com:3478").unwrap();
        assert_eq!(
            (udp.host.as_str(), udp.port, udp.transport),
            ("example.com", 3478, TurnTransport::Udp)
        );
        let tcp = parse_turn_url("turn:relay.example.com:443?transport=tcp").unwrap();
        assert_eq!((tcp.port, tcp.transport), (443, TurnTransport::Tcp));
        let tls = parse_turn_url("turns:relay.example.com:443").unwrap();
        assert_eq!(tls.transport, TurnTransport::Tls);
        assert_eq!(parse_turn_url("turn:example.com").unwrap().port, 3478);
    }

    #[test]
    fn rejects_bad_turn_urls() {
        for url in [
            "http://example.com",
            "",
            "turn:",
            "turn:host:notaport",
            "turn:host?transport=sctp",
        ] {
            assert!(parse_turn_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn relay_priority_is_lowest() {
        let relay = compute_priority(CandidateType::Relay, 65535, 1);
        let host = compute_priority(CandidateType::Host, 65535, 1);
        assert!(relay < host);
    }

    #[test]
    fn allocate_request_asks_for_udp() {
        let req = allocate_request(&[0x42; 12]).unwrap().finish();
        let m = Message::parse(&req).unwrap();
        assert_eq!(m.msg_type(), msg::ALLOCATE_REQUEST);
        assert_eq!(
            m.attr(attr::REQUESTED_TRANSPORT),
            Some(&[TRANSPORT_UDP, 0, 0, 0][..])
        );
    }

    #[test]
    fn long_term_key_matches_md5_of_user_realm_password() {
        assert_eq!(
            long_term_key("user", "realm", "pass").to_vec(),
            hex("8493fbc53ba582fb4c044c456bdc40eb")
        );
        assert_eq!(
            long_term_key("", "", "").to_vec(),
            hex("4501c091b0366d76ea3218b6cfdd8097")
        );
    }

    #[test]
    fn debug_output_hides_relay_credential() {
        let config = RelayConfig {
            servers: vec![],
            username: "user-name".into(),
            credential: "s3cret-credential".into(),
            ttl: 3600,
        };
        let shown = format!("{config:?}");
        assert!(!shown.contains("s3cret-credential"));
        assert!(!shown.contains("user-name"));
    }

    #[test]
    fn channel_data_detection_needs_channel_range_bits() {
        assert!(is_channel_data(&[0x40, 0x00, 0x00, 0x04, 1, 2, 3, 4]));
        assert!(!is_channel_data(&[0x00, 0x01, 0x00, 0x00]));
        assert!(!is_channel_data(&[0x80, 0x00, 0x00, 0x00]));
        assert!(!is_channel_data(&[0x40, 0x00]));
    }

    #[test]
    fn data_indication_detection() {
        let txn = [1u8; 12];
        let ind = MessageBuilder::new(msg::DATA_INDICATION, &txn).finish();
        assert!(is_turn_data_message(&ind));
        assert!(!is_turn_data_message(&[0u8; 10]));
    }

    #[test]
    fn error_response_carries_code_realm_and_nonce() {
        let txn = [5u8; 12];
        let data = MessageBuilder::new(0x0113, &txn)
            .attr(attr::ERROR_CODE, &[0, 0, 4, 1, b'U'])
            .unwrap()
            .attr(attr::REALM, b"example.org")
            .unwrap()
            .attr(attr::NONCE, b"abc")
            .unwrap()
            .finish();
        let response = parse_turn_response(&Message::parse(&data).unwrap()).unwrap();
        match response {
            TurnResponse::Error {
                code, realm, nonce, ..
            } => {
                assert_eq!(code, 401);
                assert_eq!(realm.as_deref(), Some("example.org"));
                assert_eq!(nonce.as_deref(), Some("abc"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn allocate_response_without_relayed_address_is_an_error() {
        let data = MessageBuilder::new(msg::ALLOCATE_RESPONSE, &[1; 12]).finish();
        assert!(parse_turn_response(&Message::parse(&data).unwrap()).is_err());
    }

    #[test]
    fn garbage_responses_never_panic() {
        let mut seed = 0xDEAD_BEEF_u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..5000 {
            let len = 20 + next() as usize % 80;
            let mut data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            data[0] &= 0x3F;
            data[4..8].copy_from_slice(&stun::MAGIC_COOKIE.to_be_bytes());
            let body = ((len - 20) & !3) as u16;
            data[2..4].copy_from_slice(&body.to_be_bytes());
            if let Some(m) = Message::parse(&data) {
                let _ = parse_turn_response(&m);
            }
        }
    }

    struct FakeTurnServer {
        socket: UdpSocket,
        key: [u8; 16],
        relay: SocketAddr,
    }

    impl FakeTurnServer {
        async fn new() -> Self {
            Self {
                socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
                key: long_term_key("alice", "example.org", "secret"),
                relay: "198.51.100.7:50000".parse().unwrap(),
            }
        }

        async fn recv(&self) -> (Vec<u8>, SocketAddr) {
            let mut buf = [0u8; 2048];
            let (len, from) = self.socket.recv_from(&mut buf).await.unwrap();
            (buf[..len].to_vec(), from)
        }

        async fn answer(&self, to: SocketAddr, message: Vec<u8>) {
            self.socket.send_to(&message, to).await.unwrap();
        }

        fn unauthorized(&self, txn: &TransactionId, code: u8, nonce: &[u8]) -> Vec<u8> {
            MessageBuilder::new(0x0113, txn)
                .attr(attr::ERROR_CODE, &[0, 0, 4, code])
                .unwrap()
                .attr(attr::REALM, b"example.org")
                .unwrap()
                .attr(attr::NONCE, nonce)
                .unwrap()
                .finish()
        }

        fn allocated(&self, txn: &TransactionId, key: &[u8]) -> Vec<u8> {
            MessageBuilder::new(msg::ALLOCATE_RESPONSE, txn)
                .attr(
                    attr::XOR_RELAYED_ADDRESS,
                    &stun::encode_xor_address(self.relay, txn),
                )
                .unwrap()
                .attr(attr::LIFETIME, &300u32.to_be_bytes())
                .unwrap()
                .with_integrity_and_fingerprint(key)
                .unwrap()
        }
    }

    async fn client_for(server: &FakeTurnServer) -> TurnClient {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        TurnClient::with_socket(
            socket,
            server.socket.local_addr().unwrap(),
            "alice",
            "secret",
        )
    }

    #[tokio::test]
    async fn allocates_after_401_then_retries_stale_nonce() {
        let server = FakeTurnServer::new().await;
        let mut client = client_for(&server).await;
        let script = async {
            let (probe, from) = server.recv().await;
            let probe = Message::parse(&probe).unwrap();
            assert!(probe.attr(attr::USERNAME).is_none());
            server
                .answer(from, server.unauthorized(probe.transaction_id(), 1, b"n1"))
                .await;

            let (first, from) = server.recv().await;
            let first = Message::parse(&first).unwrap();
            assert!(first.verify_integrity(&server.key));
            assert_eq!(first.attr(attr::NONCE), Some(&b"n1"[..]));
            server
                .answer(from, server.unauthorized(first.transaction_id(), 38, b"n2"))
                .await;

            let (second, from) = server.recv().await;
            let second = Message::parse(&second).unwrap();
            assert!(second.verify_integrity(&server.key));
            assert!(second.verify_fingerprint());
            assert_eq!(second.attr(attr::NONCE), Some(&b"n2"[..]));
            server
                .answer(from, server.allocated(second.transaction_id(), &server.key))
                .await;
        };
        let (relay, ()) = tokio::join!(client.allocate(), script);
        assert_eq!(relay.unwrap(), server.relay);
        assert_eq!(client.lifetime(), 300);
    }

    #[tokio::test]
    async fn ignores_forged_and_mismatched_responses() {
        let server = FakeTurnServer::new().await;
        let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut client = client_for(&server).await;
        let client_addr = client.local_addr().unwrap();
        let script = async {
            let (probe, from) = server.recv().await;
            let txn = *Message::parse(&probe).unwrap().transaction_id();
            server
                .answer(from, server.unauthorized(&txn, 1, b"n1"))
                .await;

            let (auth, from) = server.recv().await;
            let txn = *Message::parse(&auth).unwrap().transaction_id();
            stranger
                .send_to(&server.allocated(&txn, &server.key), client_addr)
                .await
                .unwrap();
            server
                .answer(from, server.allocated(&[0; 12], &server.key))
                .await;
            server
                .answer(from, server.allocated(&txn, b"wrong key"))
                .await;
            server
                .answer(from, server.allocated(&txn, &server.key))
                .await;
        };
        let (relay, ()) = tokio::join!(client.allocate(), script);
        assert_eq!(relay.unwrap(), server.relay);
    }

    #[tokio::test]
    async fn channel_data_maps_back_to_bound_peer_only() {
        let server = FakeTurnServer::new().await;
        let mut client = client_for(&server).await;
        let peer: SocketAddr = "203.0.113.5:4000".parse().unwrap();
        client.realm = Some("example.org".into());
        client.nonce = Some("n".into());
        let script = async {
            let (bind, from) = server.recv().await;
            let bind = Message::parse(&bind).unwrap();
            assert_eq!(bind.msg_type(), msg::CHANNEL_BIND_REQUEST);
            let ok = MessageBuilder::new(msg::CHANNEL_BIND_RESPONSE, bind.transaction_id())
                .with_integrity_and_fingerprint(&server.key)
                .unwrap();
            server.answer(from, ok).await;
        };
        let (bound, ()) = tokio::join!(client.channel_bind(peer, 0x4001), script);
        bound.unwrap();

        assert_eq!(
            client.relayed_payload(&[0x40, 0x01, 0x00, 0x02, 9, 8]),
            Some((peer, vec![9, 8]))
        );
        assert_eq!(
            client.relayed_payload(&[0x40, 0x02, 0x00, 0x02, 9, 8]),
            None
        );
        assert_eq!(
            client.relayed_payload(&[0x40, 0x01, 0x00, 0x09, 9, 8]),
            None
        );
        assert!(client.send_channel_data(0x4002, &[1]).await.is_err());
    }

    #[tokio::test]
    async fn data_indication_yields_peer_and_payload() {
        let server = FakeTurnServer::new().await;
        let client = client_for(&server).await;
        let peer: SocketAddr = "203.0.113.5:4000".parse().unwrap();
        let txn = [3u8; 12];
        let indication = MessageBuilder::new(msg::DATA_INDICATION, &txn)
            .attr(
                attr::XOR_PEER_ADDRESS,
                &stun::encode_xor_address(peer, &txn),
            )
            .unwrap()
            .attr(attr::DATA, b"rtp")
            .unwrap()
            .finish();
        server
            .answer(client.local_addr().unwrap(), indication)
            .await;
        let received = client.recv_data(Duration::from_secs(1)).await.unwrap();
        assert_eq!(received, Some((peer, b"rtp".to_vec())));
    }
}
