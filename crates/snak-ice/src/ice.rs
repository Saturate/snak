// Ported from ost (https://github.com/eisbaw/ost, src/calling/ice.rs at 0892144),
// MIT licensed; ost's notice is in LICENSE-ost next to this crate's Cargo.toml.

//! ICE (RFC 8445) for one UDP component: candidates as SDP writes them,
//! gathering, connectivity checks, and answering the peer's checks.
//!
//! Every check and every answer is authenticated with MESSAGE-INTEGRITY:
//! responses must carry the peer's password, requests ours.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::stun::{self, Message, MessageBuilder, TransactionId, attr, msg};

const CHECK_TIMEOUT: Duration = Duration::from_millis(500);
const CHECK_MAX_RETRIES: u32 = 3;
const SRFLX_TIMEOUT: Duration = Duration::from_secs(2);
const SRFLX_ATTEMPTS: u32 = 2;
const RECV_BUFFER_LEN: usize = 1500;
const RTP_COMPONENT: u8 = 1;
const DEFAULT_LOCAL_PREFERENCE: u16 = 1;
const HOST_TYPE_PREFERENCE: u32 = 126;
const SRFLX_TYPE_PREFERENCE: u32 = 100;
const RELAY_TYPE_PREFERENCE: u32 = 0;
const ROUTE_PROBE_ADDR: &str = "8.8.8.8:80";
/// ERROR-CODE for two agents in the same role (RFC 8445 7.3.1.1).
const ROLE_CONFLICT: u16 = 487;

/// ICE candidate type.
#[derive(Debug, Clone, PartialEq)]
pub enum CandidateType {
    Host,
    ServerReflexive,
    Relay,
}

/// ICE transport protocol.
#[derive(Debug, Clone, PartialEq)]
pub enum Transport {
    Udp,
    TcpActive,
    TcpPassive,
}

/// Parsed ICE candidate from SDP.
#[derive(Debug, Clone)]
pub struct IceCandidate {
    pub foundation: String,
    pub component: u8,
    pub transport: Transport,
    pub priority: u32,
    pub address: String,
    pub port: u16,
    pub candidate_type: CandidateType,
    /// For srflx/relay: the related address.
    pub raddr: Option<String>,
    pub rport: Option<u16>,
}

impl IceCandidate {
    /// Format this candidate as an SDP `a=candidate:` line (without the `a=` prefix).
    pub fn to_sdp_line(&self) -> String {
        let transport_str = match self.transport {
            Transport::Udp => "UDP",
            Transport::TcpActive => "TCP-ACT",
            Transport::TcpPassive => "TCP-PASS",
        };
        let type_str = match self.candidate_type {
            CandidateType::Host => "host",
            CandidateType::ServerReflexive => "srflx",
            CandidateType::Relay => "relay",
        };
        let mut line = format!(
            "candidate:{} {} {} {} {} {} typ {}",
            self.foundation,
            self.component,
            transport_str,
            self.priority,
            self.address,
            self.port,
            type_str
        );
        if let (Some(ra), Some(rp)) = (&self.raddr, self.rport) {
            line.push_str(&format!(" raddr {} rport {}", ra, rp));
        }
        line
    }

    fn socket_addr(&self) -> Option<SocketAddr> {
        let ip = self.address.parse().ok()?;
        Some(SocketAddr::new(ip, self.port))
    }

    fn is_udp_rtp(&self) -> bool {
        self.transport == Transport::Udp && self.component == RTP_COMPONENT
    }
}

/// ICE username fragment and password for one side.
#[derive(Clone)]
pub struct IceCredentials {
    pub ufrag: String,
    pub pwd: String,
}

impl std::fmt::Debug for IceCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceCredentials").finish_non_exhaustive()
    }
}

/// Parse an `a=candidate:` (or bare `candidate:`) line.
pub fn parse_candidate(line: &str) -> Result<IceCandidate> {
    let line = line.trim();
    let content = line
        .strip_prefix("a=candidate:")
        .or_else(|| line.strip_prefix("candidate:"))
        .context("not a candidate line")?;

    let parts: Vec<&str> = content.split_whitespace().collect();
    if parts.len() < 8 {
        bail!("candidate line has {} fields, needs 8", parts.len());
    }

    let transport = match parts[2].to_ascii_uppercase().as_str() {
        "UDP" => Transport::Udp,
        "TCP-ACT" => Transport::TcpActive,
        "TCP-PASS" => Transport::TcpPassive,
        other => bail!("unsupported candidate transport {other}"),
    };
    if parts[6] != "typ" {
        bail!("expected 'typ' in candidate line");
    }
    let candidate_type = match parts[7] {
        "host" => CandidateType::Host,
        "srflx" => CandidateType::ServerReflexive,
        "relay" => CandidateType::Relay,
        other => bail!("unknown candidate type {other}"),
    };

    let mut raddr = None;
    let mut rport = None;
    let mut rest = parts[8..].iter();
    while let Some(key) = rest.next() {
        match *key {
            "raddr" => raddr = rest.next().map(|v| v.to_string()),
            "rport" => {
                rport = rest
                    .next()
                    .map(|v| v.parse())
                    .transpose()
                    .context("bad rport")?
            }
            _ => {}
        }
    }

    Ok(IceCandidate {
        foundation: parts[0].to_string(),
        component: parts[1].parse().context("bad component")?,
        transport,
        priority: parts[3].parse().context("bad priority")?,
        address: parts[4].to_string(),
        port: parts[5].parse().context("bad port")?,
        candidate_type,
        raddr,
        rport,
    })
}

/// Candidates from the audio section of an SDP.
pub fn parse_candidates_from_sdp(sdp: &str) -> Vec<IceCandidate> {
    parse_candidates_from_sdp_section(sdp, "audio")
}

/// Candidates from one media section (`audio`, `video`) of an SDP. Lines
/// that don't parse are skipped.
pub fn parse_candidates_from_sdp_section(sdp: &str, section_type: &str) -> Vec<IceCandidate> {
    let prefix = format!("m={section_type}");
    let mut in_target = false;
    let mut candidates = Vec::new();
    for line in sdp.lines().map(str::trim) {
        if line.starts_with("m=") {
            in_target = line.starts_with(&prefix);
        }
        if in_target
            && line.starts_with("a=candidate:")
            && let Ok(c) = parse_candidate(line)
        {
            candidates.push(c);
        }
    }
    candidates
}

/// The highest-priority UDP RTP candidate, without checking it.
pub fn select_remote_candidate(candidates: &[IceCandidate]) -> Option<SocketAddr> {
    by_priority(candidates)
        .into_iter()
        .find_map(IceCandidate::socket_addr)
}

fn by_priority(candidates: &[IceCandidate]) -> Vec<&IceCandidate> {
    let mut udp_rtp: Vec<&IceCandidate> = candidates.iter().filter(|c| c.is_udp_rtp()).collect();
    udp_rtp.sort_by_key(|c| std::cmp::Reverse(c.priority));
    udp_rtp
}

/// RFC 8445 5.1.2.1 candidate priority.
pub fn compute_priority(ctype: CandidateType, local_preference: u16, component: u8) -> u32 {
    let type_preference = match ctype {
        CandidateType::Host => HOST_TYPE_PREFERENCE,
        CandidateType::ServerReflexive => SRFLX_TYPE_PREFERENCE,
        CandidateType::Relay => RELAY_TYPE_PREFERENCE,
    };
    (type_preference << 24) | (u32::from(local_preference) << 8) | (256 - u32::from(component))
}

/// A Binding Request with no attributes, for asking a STUN server our
/// public address.
pub fn build_stun_binding_request(transaction_id: &TransactionId) -> Vec<u8> {
    MessageBuilder::new(msg::BINDING_REQUEST, transaction_id).finish()
}

/// An ICE connectivity check: USERNAME `remote_ufrag:local_ufrag`,
/// PRIORITY, the role attribute, MESSAGE-INTEGRITY keyed with the remote
/// password, and FINGERPRINT. The controlling side also nominates.
pub fn build_ice_binding_request(
    transaction_id: &TransactionId,
    username: &str,
    key: &[u8],
    priority: u32,
    controlling: bool,
    tie_breaker: u64,
) -> Result<Vec<u8>> {
    let builder = MessageBuilder::new(msg::BINDING_REQUEST, transaction_id)
        .attr(attr::USERNAME, username.as_bytes())?
        .attr(attr::PRIORITY, &priority.to_be_bytes())?;
    let builder = if controlling {
        builder
            .attr(attr::ICE_CONTROLLING, &tie_breaker.to_be_bytes())?
            .attr(attr::USE_CANDIDATE, &[])?
    } else {
        builder.attr(attr::ICE_CONTROLLED, &tie_breaker.to_be_bytes())?
    };
    builder.with_integrity_and_fingerprint(key)
}

/// A Binding Success Response telling `mapped_addr` its address; with a
/// key it carries MESSAGE-INTEGRITY and FINGERPRINT.
pub fn build_binding_response(
    transaction_id: &TransactionId,
    mapped_addr: SocketAddr,
    key: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let builder = MessageBuilder::new(msg::BINDING_RESPONSE, transaction_id).attr(
        attr::XOR_MAPPED_ADDRESS,
        &stun::encode_xor_address(mapped_addr, transaction_id),
    )?;
    match key {
        Some(key) => builder.with_integrity_and_fingerprint(key),
        None => Ok(builder.finish()),
    }
}

/// A 487 Role Conflict answer to a peer's check, signed with our password.
pub fn build_role_conflict_response(transaction_id: &TransactionId, key: &[u8]) -> Result<Vec<u8>> {
    MessageBuilder::new(msg::BINDING_ERROR_RESPONSE, transaction_id)
        .attr(
            attr::ERROR_CODE,
            &stun::encode_error_code(ROLE_CONFLICT, "Role Conflict"),
        )?
        .with_integrity_and_fingerprint(key)
}

/// Whether a datagram is any STUN message.
pub fn is_stun_message(data: &[u8]) -> bool {
    Message::parse(data).is_some()
}

/// Whether a datagram is a Binding Success Response.
pub fn is_stun_response(data: &[u8]) -> bool {
    Message::parse(data).is_some_and(|m| m.msg_type() == msg::BINDING_RESPONSE)
}

/// Whether a datagram is a Binding Request.
pub fn is_stun_request(data: &[u8]) -> bool {
    Message::parse(data).is_some_and(|m| m.msg_type() == msg::BINDING_REQUEST)
}

/// The transaction ID of a STUN message.
pub fn get_transaction_id(data: &[u8]) -> Option<TransactionId> {
    Message::parse(data).map(|m| *m.transaction_id())
}

/// The mapped address from a Binding Success Response (XOR-MAPPED-ADDRESS,
/// or MAPPED-ADDRESS from old servers).
pub fn parse_binding_response(data: &[u8]) -> Option<SocketAddr> {
    let m = Message::parse(data)?;
    if m.msg_type() != msg::BINDING_RESPONSE {
        return None;
    }
    mapped_address(&m)
}

fn mapped_address(m: &Message<'_>) -> Option<SocketAddr> {
    m.attr(attr::XOR_MAPPED_ADDRESS)
        .and_then(|v| stun::decode_xor_address(v, m.transaction_id()))
        .or_else(|| m.attr(attr::MAPPED_ADDRESS).and_then(stun::decode_address))
}

/// Check MESSAGE-INTEGRITY of a STUN message in constant time.
pub fn verify_message_integrity(data: &[u8], key: &[u8]) -> bool {
    Message::parse(data).is_some_and(|m| m.verify_integrity(key))
}

/// The host candidate for a bound socket. For a wildcard bind, the address
/// the OS would route outbound traffic from (no packet is sent).
pub fn gather_host_candidates(local_addr: SocketAddr) -> Vec<IceCandidate> {
    let ip = if local_addr.ip().is_unspecified() {
        let Some(ip) = default_route_ip() else {
            return Vec::new();
        };
        ip
    } else {
        local_addr.ip()
    };
    vec![IceCandidate {
        foundation: "1".into(),
        component: RTP_COMPONENT,
        transport: Transport::Udp,
        priority: compute_priority(CandidateType::Host, DEFAULT_LOCAL_PREFERENCE, RTP_COMPONENT),
        address: ip.to_string(),
        port: local_addr.port(),
        candidate_type: CandidateType::Host,
        raddr: None,
        rport: None,
    }]
}

fn default_route_ip() -> Option<std::net::IpAddr> {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect(ROUTE_PROBE_ADDR).ok()?;
    Some(probe.local_addr().ok()?.ip())
}

/// Ask a STUN server for our public address. Only a response from that
/// server with our transaction ID counts. `None` if it never answers.
pub async fn gather_srflx_candidate(
    socket: &UdpSocket,
    stun_server: SocketAddr,
) -> Option<IceCandidate> {
    let local_addr = socket.local_addr().ok()?;
    let txn = stun::new_transaction_id().ok()?;
    let request = build_stun_binding_request(&txn);
    let mut buf = [0u8; RECV_BUFFER_LEN];

    for _ in 0..SRFLX_ATTEMPTS {
        socket.send_to(&request, stun_server).await.ok()?;
        let deadline = tokio::time::Instant::now() + SRFLX_TIMEOUT;
        while let Some((len, from)) = recv_until(socket, &mut buf, deadline).await {
            if from != stun_server {
                continue;
            }
            let Some(m) = Message::parse(&buf[..len]) else {
                continue;
            };
            if m.msg_type() != msg::BINDING_RESPONSE || *m.transaction_id() != txn {
                continue;
            }
            let mapped = mapped_address(&m)?;
            return Some(IceCandidate {
                foundation: "2".into(),
                component: RTP_COMPONENT,
                transport: Transport::Udp,
                priority: compute_priority(
                    CandidateType::ServerReflexive,
                    DEFAULT_LOCAL_PREFERENCE,
                    RTP_COMPONENT,
                ),
                address: mapped.ip().to_string(),
                port: mapped.port(),
                candidate_type: CandidateType::ServerReflexive,
                raddr: Some(local_addr.ip().to_string()),
                rport: Some(local_addr.port()),
            });
        }
    }
    None
}

async fn recv_until(
    socket: &UdpSocket,
    buf: &mut [u8],
    deadline: tokio::time::Instant,
) -> Option<(usize, SocketAddr)> {
    match tokio::time::timeout_at(deadline, socket.recv_from(buf)).await {
        Ok(Ok(received)) => Some(received),
        Ok(Err(_)) | Err(_) => None,
    }
}

/// STUN datagrams someone else read off a socket, with who sent them.
pub type StunTap = mpsc::Receiver<(Vec<u8>, SocketAddr)>;

/// Where a connectivity check reads its replies: the socket itself, or a
/// tap fed by whoever already reads the socket (a running media session).
enum Inbox<'a> {
    Socket,
    Tap(&'a mut StunTap),
}

impl Inbox<'_> {
    async fn recv_until(
        &mut self,
        socket: &UdpSocket,
        buf: &mut [u8],
        deadline: tokio::time::Instant,
    ) -> Option<(usize, SocketAddr)> {
        match self {
            Self::Socket => recv_until(socket, buf, deadline).await,
            Self::Tap(tap) => {
                let (data, from) = tokio::time::timeout_at(deadline, tap.recv()).await.ok()??;
                let len = data.len().min(buf.len());
                buf[..len].copy_from_slice(&data[..len]);
                Some((len, from))
            }
        }
    }
}

/// The pair that passed a connectivity check.
#[derive(Debug, Clone)]
pub struct IceCheckResult {
    /// Where to send media.
    pub remote_addr: SocketAddr,
    /// Our address as the peer sees it.
    pub mapped_addr: SocketAddr,
}

/// What came back for one of our checks.
#[derive(Debug, PartialEq, Eq)]
enum CheckReply {
    Success(SocketAddr),
    /// The peer is in our role too and won the tie-break.
    RoleConflict,
}

/// Runs our checks and answers the peer's, on one socket. The role starts
/// as given and switches when the peer turns out to hold it too
/// (RFC 8445 7.2.5.1 and 7.3.1.1).
pub struct IceAgent {
    local_creds: IceCredentials,
    remote_creds: IceCredentials,
    controlling: AtomicBool,
    tie_breaker: u64,
}

impl std::fmt::Debug for IceAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceAgent")
            .field("controlling", &self.is_controlling())
            .finish_non_exhaustive()
    }
}

impl IceAgent {
    pub fn new(
        local_creds: IceCredentials,
        remote_creds: IceCredentials,
        controlling: bool,
    ) -> Result<Self> {
        Ok(Self {
            local_creds,
            remote_creds,
            controlling: AtomicBool::new(controlling),
            tie_breaker: stun::random_u64()?,
        })
    }

    /// Whether we nominate pairs; this changes after a role conflict.
    pub fn is_controlling(&self) -> bool {
        self.controlling.load(Ordering::Relaxed)
    }

    fn set_controlling(&self, controlling: bool) {
        self.controlling.store(controlling, Ordering::Relaxed);
    }

    /// Check remote UDP candidates in priority order and return the first
    /// that answers with a response signed by the remote password. The
    /// peer's own checks arriving meanwhile are answered on the same socket.
    pub async fn check_connectivity(
        &self,
        socket: &UdpSocket,
        remote_candidates: &[IceCandidate],
    ) -> Result<IceCheckResult> {
        self.check(socket, Inbox::Socket, remote_candidates).await
    }

    /// Like [`Self::check_connectivity`], for a socket someone else keeps
    /// reading: checks go out on `socket`, and their replies come in on
    /// `replies`. The reader answers the peer's own checks meanwhile. This
    /// is how a running call restarts ICE without stopping its media.
    pub async fn check_connectivity_tapped(
        &self,
        socket: &UdpSocket,
        replies: &mut StunTap,
        remote_candidates: &[IceCandidate],
    ) -> Result<IceCheckResult> {
        self.check(socket, Inbox::Tap(replies), remote_candidates)
            .await
    }

    async fn check(
        &self,
        socket: &UdpSocket,
        mut inbox: Inbox<'_>,
        remote_candidates: &[IceCandidate],
    ) -> Result<IceCheckResult> {
        let candidates: Vec<SocketAddr> = by_priority(remote_candidates)
            .into_iter()
            .filter_map(IceCandidate::socket_addr)
            .collect();
        if candidates.is_empty() {
            bail!("no UDP candidates to check");
        }
        for candidate in &candidates {
            if let Some(result) = self.check_candidate(socket, &mut inbox, *candidate).await? {
                return Ok(result);
            }
        }
        bail!("all {} ICE connectivity checks failed", candidates.len())
    }

    async fn check_candidate(
        &self,
        socket: &UdpSocket,
        inbox: &mut Inbox<'_>,
        candidate: SocketAddr,
    ) -> Result<Option<IceCheckResult>> {
        let username = format!("{}:{}", self.remote_creds.ufrag, self.local_creds.ufrag);
        let local_priority =
            compute_priority(CandidateType::Host, DEFAULT_LOCAL_PREFERENCE, RTP_COMPONENT);
        let mut buf = [0u8; RECV_BUFFER_LEN];

        for _ in 0..CHECK_MAX_RETRIES {
            let txn = stun::new_transaction_id()?;
            let request = build_ice_binding_request(
                &txn,
                &username,
                self.remote_creds.pwd.as_bytes(),
                local_priority,
                self.is_controlling(),
                self.tie_breaker,
            )?;
            socket
                .send_to(&request, candidate)
                .await
                .with_context(|| format!("ICE check send to {candidate} failed"))?;

            let deadline = tokio::time::Instant::now() + CHECK_TIMEOUT;
            while let Some((len, from)) = inbox.recv_until(socket, &mut buf, deadline).await {
                let data = &buf[..len];
                if let Some(response) = self.answer(data, from)? {
                    let _ = socket.send_to(&response, from).await;
                    continue;
                }
                if from != candidate {
                    continue;
                }
                match self.check_response(data, &txn) {
                    Some(CheckReply::Success(mapped)) => {
                        return Ok(Some(IceCheckResult {
                            remote_addr: candidate,
                            mapped_addr: mapped,
                        }));
                    }
                    Some(CheckReply::RoleConflict) => {
                        self.set_controlling(!self.is_controlling());
                        break;
                    }
                    None => {}
                }
            }
        }
        Ok(None)
    }

    fn check_response(&self, data: &[u8], txn: &TransactionId) -> Option<CheckReply> {
        let m = Message::parse(data)?;
        if m.transaction_id() != txn || !m.verify_integrity(self.remote_creds.pwd.as_bytes()) {
            return None;
        }
        match m.msg_type() {
            msg::BINDING_RESPONSE => mapped_address(&m).map(CheckReply::Success),
            msg::BINDING_ERROR_RESPONSE => m
                .attr(attr::ERROR_CODE)
                .and_then(stun::decode_error_code)
                .filter(|(code, _)| *code == ROLE_CONFLICT)
                .map(|_| CheckReply::RoleConflict),
            _ => None,
        }
    }

    /// Settles a check whose role attribute clashes with ours: true when we
    /// keep our role and the peer gets a 487 (RFC 8445 7.3.1.1).
    fn we_win_role_conflict(&self, m: &Message<'_>) -> bool {
        let tie_breaker = |kind| {
            m.attr(kind)
                .and_then(|v| <[u8; 8]>::try_from(v).ok())
                .map(u64::from_be_bytes)
        };
        let controlling = self.is_controlling();
        let clash = if controlling {
            tie_breaker(attr::ICE_CONTROLLING)
        } else {
            tie_breaker(attr::ICE_CONTROLLED)
        };
        let Some(theirs) = clash else {
            return false;
        };
        let ours_higher = self.tie_breaker >= theirs;
        if controlling == ours_higher {
            return true;
        }
        self.set_controlling(!controlling);
        false
    }

    /// The response to send back if `data` is a peer's check addressed to
    /// us (USERNAME starts with our ufrag) and signed with our password.
    pub fn answer(&self, data: &[u8], from: SocketAddr) -> Result<Option<Vec<u8>>> {
        let Some(m) = Message::parse(data) else {
            return Ok(None);
        };
        if m.msg_type() != msg::BINDING_REQUEST {
            return Ok(None);
        }
        let addressed_to_us = m.attr(attr::USERNAME).is_some_and(|u| {
            u.strip_prefix(self.local_creds.ufrag.as_bytes())
                .is_some_and(|rest| rest.first() == Some(&b':'))
        });
        if !addressed_to_us || !m.verify_integrity(self.local_creds.pwd.as_bytes()) {
            return Ok(None);
        }
        if self.we_win_role_conflict(&m) {
            return build_role_conflict_response(
                m.transaction_id(),
                self.local_creds.pwd.as_bytes(),
            )
            .map(Some);
        }
        build_binding_response(
            m.transaction_id(),
            from,
            Some(self.local_creds.pwd.as_bytes()),
        )
        .map(Some)
    }

    /// Answer a peer's check on `socket`. Returns the peer's address when
    /// the request was valid and answered.
    pub async fn handle_stun_request(
        &self,
        socket: &UdpSocket,
        data: &[u8],
        from: SocketAddr,
    ) -> Option<SocketAddr> {
        let response = self.answer(data, from).ok()??;
        socket.send_to(&response, from).await.ok()?;
        Some(from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(ufrag: &str, pwd: &str) -> IceCredentials {
        IceCredentials {
            ufrag: ufrag.into(),
            pwd: pwd.into(),
        }
    }

    fn host(addr: SocketAddr, priority: u32) -> IceCandidate {
        IceCandidate {
            foundation: "1".into(),
            component: 1,
            transport: Transport::Udp,
            priority,
            address: addr.ip().to_string(),
            port: addr.port(),
            candidate_type: CandidateType::Host,
            raddr: None,
            rport: None,
        }
    }

    #[test]
    fn parses_host_candidate() {
        let c = parse_candidate("a=candidate:1 1 UDP 2130706431 10.0.0.1 21730 typ host").unwrap();
        assert_eq!(c.foundation, "1");
        assert_eq!(c.component, 1);
        assert_eq!(c.transport, Transport::Udp);
        assert_eq!(c.priority, 2130706431);
        assert_eq!(c.address, "10.0.0.1");
        assert_eq!(c.port, 21730);
        assert_eq!(c.candidate_type, CandidateType::Host);
        assert!(c.raddr.is_none());
    }

    #[test]
    fn parses_relay_candidate() {
        let c = parse_candidate(
            "a=candidate:3 1 UDP 184548351 52.114.0.1 27882 typ relay raddr 10.0.0.1 rport 11632",
        )
        .unwrap();
        assert_eq!(c.candidate_type, CandidateType::Relay);
        assert_eq!(c.raddr.as_deref(), Some("10.0.0.1"));
        assert_eq!(c.rport, Some(11632));
    }

    #[test]
    fn parses_srflx_candidate() {
        let c = parse_candidate(
            "a=candidate:6 1 UDP 1694234111 203.0.113.1 11632 typ srflx raddr 10.0.0.1 rport 11632",
        )
        .unwrap();
        assert_eq!(c.candidate_type, CandidateType::ServerReflexive);
    }

    #[test]
    fn rejects_short_or_malformed_candidate_lines() {
        for line in [
            "a=candidate:1 1 UDP 1 10.0.0.1 1 typ",
            "a=candidate:1 1 SCTP 1 10.0.0.1 1 typ host",
            "a=candidate:1 x UDP 1 10.0.0.1 1 typ host",
            "a=candidate:1 1 UDP 1 10.0.0.1 1 type host",
            "a=candidate:1 1 UDP 1 10.0.0.1 1 typ host raddr 1.2.3.4 rport x",
            "a=fingerprint:sha-256 00",
        ] {
            assert!(parse_candidate(line).is_err(), "{line}");
        }
    }

    #[test]
    fn selects_highest_priority_udp_rtp_candidate() {
        let candidates = vec![
            host("52.114.0.1:27882".parse().unwrap(), 184548351),
            host("10.0.0.1:21730".parse().unwrap(), 2130706431),
        ];
        assert_eq!(
            select_remote_candidate(&candidates).unwrap().to_string(),
            "10.0.0.1:21730"
        );
    }

    #[test]
    fn parses_only_the_requested_sdp_section() {
        let sdp = "v=0\r\n\
            m=audio 21730 RTP/SAVP 0\r\n\
            a=candidate:1 1 UDP 2130706431 10.0.0.1 21730 typ host\r\n\
            a=candidate:1 2 UDP 2130705918 10.0.0.1 21731 typ host\r\n\
            a=candidate:3 1 UDP 184548351 52.0.0.1 27882 typ relay raddr 10.0.0.1 rport 11632\r\n\
            m=video 14606 RTP/SAVP 122\r\n\
            a=candidate:1 1 UDP 2130706431 10.0.0.1 14606 typ host\r\n";
        assert_eq!(parse_candidates_from_sdp(sdp).len(), 3);
        assert_eq!(parse_candidates_from_sdp_section(sdp, "video").len(), 1);
    }

    #[test]
    fn plain_binding_request_is_header_only() {
        let req = build_stun_binding_request(&[1u8; 12]);
        assert_eq!(req.len(), 20);
        assert_eq!(&req[0..2], &[0x00, 0x01]);
        assert_eq!(&req[4..8], &[0x21, 0x12, 0xA4, 0x42]);
        assert!(is_stun_request(&req));
        assert!(!is_stun_response(&req));
    }

    #[test]
    fn ice_request_verifies_with_key_and_fingerprint() {
        let request = build_ice_binding_request(
            &[0x42; 12],
            "remote:local",
            b"testpassword",
            100,
            true,
            0xDEAD,
        )
        .unwrap();
        assert!(is_stun_request(&request));
        assert!(verify_message_integrity(&request, b"testpassword"));
        assert!(!verify_message_integrity(&request, b"wrongkey"));
        let m = Message::parse(&request).unwrap();
        assert!(m.verify_fingerprint());
        assert!(m.attr(attr::USE_CANDIDATE).is_some());
        assert!(m.attr(attr::ICE_CONTROLLING).is_some());
    }

    #[test]
    fn controlled_request_does_not_nominate() {
        let request = build_ice_binding_request(&[1; 12], "r:l", b"pw", 100, false, 1).unwrap();
        let m = Message::parse(&request).unwrap();
        assert!(m.attr(attr::USE_CANDIDATE).is_none());
        assert!(m.attr(attr::ICE_CONTROLLED).is_some());
    }

    #[test]
    fn binding_response_round_trips_mapped_address() {
        let addr: SocketAddr = "10.0.0.1:5000".parse().unwrap();
        let response = build_binding_response(&[0xAB; 12], addr, None).unwrap();
        assert!(is_stun_response(&response));
        assert_eq!(parse_binding_response(&response), Some(addr));
        assert_eq!(get_transaction_id(&response), Some([0xAB; 12]));
    }

    #[test]
    fn candidate_formats_as_sdp() {
        let mut c = host("10.0.0.1:21730".parse().unwrap(), 2130706431);
        assert_eq!(
            c.to_sdp_line(),
            "candidate:1 1 UDP 2130706431 10.0.0.1 21730 typ host"
        );
        c.candidate_type = CandidateType::ServerReflexive;
        c.raddr = Some("10.0.0.2".into());
        c.rport = Some(21731);
        assert!(
            c.to_sdp_line()
                .ends_with("typ srflx raddr 10.0.0.2 rport 21731")
        );
    }

    #[test]
    fn host_candidate_uses_bound_address() {
        let candidates = gather_host_candidates("192.168.1.100:5000".parse().unwrap());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].address, "192.168.1.100");
        assert_eq!(candidates[0].port, 5000);
        assert_eq!(candidates[0].candidate_type, CandidateType::Host);
    }

    #[test]
    fn host_outranks_srflx_outranks_relay() {
        let host = compute_priority(CandidateType::Host, 65535, 1);
        let srflx = compute_priority(CandidateType::ServerReflexive, 65535, 1);
        let relay = compute_priority(CandidateType::Relay, 65535, 1);
        assert!(host > srflx && srflx > relay);
    }

    #[test]
    fn debug_output_hides_ice_password() {
        let shown = format!("{:?}", creds("ufrag", "s3cret-pwd"));
        assert!(!shown.contains("s3cret-pwd"));
    }

    #[test]
    fn answers_only_checks_signed_with_our_password_for_our_ufrag() {
        let agent = IceAgent::new(creds("me", "my-pwd"), creds("peer", "peer-pwd"), false).unwrap();
        let from: SocketAddr = "10.0.0.9:4000".parse().unwrap();
        let good = build_ice_binding_request(&[1; 12], "me:peer", b"my-pwd", 1, true, 1).unwrap();
        let wrong_key =
            build_ice_binding_request(&[2; 12], "me:peer", b"peer-pwd", 1, true, 1).unwrap();
        let wrong_user =
            build_ice_binding_request(&[3; 12], "mex:peer", b"my-pwd", 1, true, 1).unwrap();
        let unsigned = build_stun_binding_request(&[4; 12]);

        let response = agent.answer(&good, from).unwrap().unwrap();
        assert_eq!(parse_binding_response(&response), Some(from));
        assert!(verify_message_integrity(&response, b"my-pwd"));
        for rejected in [wrong_key, wrong_user, unsigned] {
            assert!(agent.answer(&rejected, from).unwrap().is_none());
        }
    }

    #[test]
    fn response_with_wrong_key_or_transaction_is_not_success() {
        let agent = IceAgent::new(creds("me", "my-pwd"), creds("peer", "peer-pwd"), true).unwrap();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let txn = [9u8; 12];
        let good = build_binding_response(&txn, addr, Some(b"peer-pwd")).unwrap();
        let forged = build_binding_response(&txn, addr, Some(b"guess")).unwrap();
        let unsigned = build_binding_response(&txn, addr, None).unwrap();
        assert_eq!(
            agent.check_response(&good, &txn),
            Some(CheckReply::Success(addr))
        );
        assert_eq!(agent.check_response(&good, &[8; 12]), None);
        assert_eq!(agent.check_response(&forged, &txn), None);
        assert_eq!(agent.check_response(&unsigned, &txn), None);
    }

    #[tokio::test]
    async fn two_agents_on_loopback_pass_each_others_checks() {
        let a_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let a_addr = a_sock.local_addr().unwrap();
        let b_addr = b_sock.local_addr().unwrap();
        let a = IceAgent::new(
            creds("aaaa", "a-password"),
            creds("bbbb", "b-password"),
            true,
        )
        .unwrap();
        let b = IceAgent::new(
            creds("bbbb", "b-password"),
            creds("aaaa", "a-password"),
            false,
        )
        .unwrap();

        let to_b = [host(b_addr, 1)];
        let to_a = [host(a_addr, 1)];
        let (ra, rb) = tokio::join!(
            a.check_connectivity(&a_sock, &to_b),
            b.check_connectivity(&b_sock, &to_a),
        );
        let ra = ra.unwrap();
        let rb = rb.unwrap();
        assert_eq!(ra.remote_addr, b_addr);
        assert_eq!(ra.mapped_addr, a_addr);
        assert_eq!(rb.remote_addr, a_addr);
        assert_eq!(rb.mapped_addr, b_addr);
    }

    #[tokio::test]
    async fn a_tapped_check_reads_replies_from_whoever_reads_the_socket() {
        let a_sock = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let b_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_addr = b_sock.local_addr().unwrap();
        let a = IceAgent::new(creds("aaaa", "a-pass"), creds("bbbb", "b-pass"), true).unwrap();
        let b = IceAgent::new(creds("bbbb", "b-pass"), creds("aaaa", "a-pass"), false).unwrap();
        let responder = async {
            let mut buf = [0u8; 1500];
            loop {
                let (len, from) = b_sock.recv_from(&mut buf).await.unwrap();
                b.handle_stun_request(&b_sock, &buf[..len], from).await;
            }
        };
        let (tx, mut tap) = mpsc::channel(64);
        let reader_sock = a_sock.clone();
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            loop {
                let (len, from) = reader_sock.recv_from(&mut buf).await.unwrap();
                if is_stun_response(&buf[..len]) {
                    tx.try_send((buf[..len].to_vec(), from)).ok();
                }
            }
        });
        let to_b = [host(b_addr, 1)];
        tokio::select! {
            result = a.check_connectivity_tapped(&a_sock, &mut tap, &to_b) => {
                assert_eq!(result.unwrap().remote_addr, b_addr);
            }
            _ = responder => unreachable!(),
        }
        reader.abort();
    }

    #[tokio::test]
    async fn check_fails_against_peer_with_other_password() {
        let a_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_addr = b_sock.local_addr().unwrap();
        let a = IceAgent::new(creds("aaaa", "a-password"), creds("bbbb", "stale"), true).unwrap();
        let b = IceAgent::new(
            creds("bbbb", "b-password"),
            creds("aaaa", "a-password"),
            false,
        )
        .unwrap();
        let responder = async {
            let mut buf = [0u8; 1500];
            loop {
                let (len, from) = b_sock.recv_from(&mut buf).await.unwrap();
                b.handle_stun_request(&b_sock, &buf[..len], from).await;
            }
        };
        let to_b = [host(b_addr, 1)];
        tokio::select! {
            result = a.check_connectivity(&a_sock, &to_b) => assert!(result.is_err()),
            _ = responder => unreachable!(),
        }
    }

    fn agent(controlling: bool, tie_breaker: u64) -> IceAgent {
        IceAgent {
            local_creds: creds("me", "my-pwd"),
            remote_creds: creds("peer", "peer-pwd"),
            controlling: AtomicBool::new(controlling),
            tie_breaker,
        }
    }

    fn is_role_conflict(response: &[u8]) -> bool {
        Message::parse(response).is_some_and(|m| {
            m.msg_type() == msg::BINDING_ERROR_RESPONSE
                && m.attr(attr::ERROR_CODE)
                    .and_then(stun::decode_error_code)
                    .is_some_and(|(code, _)| code == ROLE_CONFLICT)
        })
    }

    #[test]
    fn a_signed_487_reply_is_a_role_conflict() {
        let agent = agent(true, 5);
        let txn = [7u8; 12];
        let conflict = build_role_conflict_response(&txn, b"peer-pwd").unwrap();
        assert_eq!(
            agent.check_response(&conflict, &txn),
            Some(CheckReply::RoleConflict)
        );
        let forged = build_role_conflict_response(&txn, b"guess").unwrap();
        assert_eq!(agent.check_response(&forged, &txn), None);
    }

    #[test]
    fn a_clashing_check_is_settled_by_the_tie_breaker() {
        let from: SocketAddr = "10.0.0.9:4000".parse().unwrap();
        let check = |controlling: bool, tie_breaker: u64| {
            build_ice_binding_request(&[1; 12], "me:peer", b"my-pwd", 1, controlling, tie_breaker)
                .unwrap()
        };

        let keeps = agent(true, 10);
        assert!(is_role_conflict(
            &keeps.answer(&check(true, 5), from).unwrap().unwrap()
        ));
        assert!(keeps.is_controlling());

        let yields = agent(true, 5);
        let response = yields.answer(&check(true, 10), from).unwrap().unwrap();
        assert_eq!(parse_binding_response(&response), Some(from));
        assert!(!yields.is_controlling());

        let takes_over = agent(false, 10);
        let response = takes_over.answer(&check(false, 5), from).unwrap().unwrap();
        assert_eq!(parse_binding_response(&response), Some(from));
        assert!(takes_over.is_controlling());

        let stays = agent(false, 5);
        assert!(is_role_conflict(
            &stays.answer(&check(false, 10), from).unwrap().unwrap()
        ));
        assert!(!stays.is_controlling());

        let no_clash = agent(false, 5);
        let response = no_clash.answer(&check(true, 10), from).unwrap().unwrap();
        assert_eq!(parse_binding_response(&response), Some(from));
        assert!(!no_clash.is_controlling());
    }

    #[tokio::test]
    async fn a_check_answered_with_487_switches_role_and_retries() {
        let a_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_addr = b_sock.local_addr().unwrap();
        let a = IceAgent {
            local_creds: creds("aaaa", "a-password"),
            remote_creds: creds("bbbb", "b-password"),
            controlling: AtomicBool::new(true),
            tie_breaker: 1,
        };
        let b = IceAgent {
            local_creds: creds("bbbb", "b-password"),
            remote_creds: creds("aaaa", "a-password"),
            controlling: AtomicBool::new(true),
            tie_breaker: 2,
        };
        let responder = async {
            let mut buf = [0u8; RECV_BUFFER_LEN];
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while let Some((len, from)) = recv_until(&b_sock, &mut buf, deadline).await {
                if let Ok(Some(response)) = b.answer(&buf[..len], from) {
                    let _ = b_sock.send_to(&response, from).await;
                }
            }
        };
        let to_b = [host(b_addr, 1)];
        let checked = tokio::select! {
            result = a.check_connectivity(&a_sock, &to_b) => result,
            () = responder => panic!("responder stopped first"),
        };
        assert_eq!(checked.unwrap().remote_addr, b_addr);
        assert!(!a.is_controlling());
        assert!(b.is_controlling());
    }
}
