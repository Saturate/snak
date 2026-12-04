// Ported from ost (https://github.com/eisbaw/ost, src/calling/ice.rs at 0892144),
// MIT licensed; ost's notice is in LICENSE-ost next to this crate's Cargo.toml.

//! ICE candidates as SDP writes them. The rest of ost's ice.rs (STUN,
//! gathering, connectivity checks) comes with #63.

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
}
