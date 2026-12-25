//! DTLS-SRTP (RFC 5763, RFC 5764): SRTP keys agreed in a DTLS handshake
//! on the media path instead of carried in the SDP.
//!
//! Each call makes a [`DtlsIdentity`], an ephemeral self-signed ECDSA
//! P-256 certificate, and puts its SHA-256 [`Fingerprint`] in its SDP with
//! a [`Setup`] attribute. The far end does the same; whoever is
//! [`DtlsRole::Client`] starts the handshake once ICE has a path. The peer's
//! certificate must hash to the fingerprint its SDP gave, or the handshake
//! fails. The handshake exports keying material for
//! `SRTP_AES128_CM_HMAC_SHA1_80`, the one profile `snak-rtp` speaks.
//!
//! The handshake itself is [`dimpl`]'s sans-IO state machine; the media
//! session feeds it datagrams and timers (see [`crate::media`]).

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use dimpl::{Config, Dtls, DtlsCertificate, Output, SrtpProfile};

use crate::srtp::SrtpKeyingMaterial;

const FINGERPRINT_ALGORITHM: &str = "sha-256";
const SHA256_LEN: usize = 32;
const MASTER_KEY_LEN: usize = 16;
const MASTER_SALT_LEN: usize = 14;
const EXPORTED_LEN: usize = 2 * (MASTER_KEY_LEN + MASTER_SALT_LEN);
/// SDES tags mean nothing for DTLS-exported keys.
const NO_SDES_TAG: u32 = 0;
const POLL_BUFFER_LEN: usize = 2048;
/// How long one handshake may take to give keys, retries included. Below
/// the time a call waits for its keys, so a stalled handshake fails while
/// the call still listens. Shorter in this crate's tests, which wait it out.
pub const HANDSHAKE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(6)
} else {
    Duration::from_secs(20)
};

/// A certificate's SHA-256 hash, as `a=fingerprint:sha-256` carries it.
#[derive(Clone, PartialEq, Eq)]
pub struct Fingerprint([u8; SHA256_LEN]);

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Fingerprint(sha-256)")
    }
}

impl Fingerprint {
    pub fn of_certificate(der: &[u8]) -> Result<Self> {
        let hash = dimpl::certificate::calculate_fingerprint(der);
        let bytes = hash
            .try_into()
            .map_err(|_| anyhow!("SHA-256 gave a hash that isn't 32 bytes"))?;
        Ok(Self(bytes))
    }

    /// Reads the value of an `a=fingerprint:` attribute, such as
    /// `sha-256 AB:CD:...`. Other hash functions are refused, as Snak can't
    /// check a certificate against them.
    pub fn parse(value: &str) -> Result<Self> {
        let mut parts = value.split_whitespace();
        let algorithm = parts.next().context("empty fingerprint")?;
        if !algorithm.eq_ignore_ascii_case(FINGERPRINT_ALGORITHM) {
            bail!("fingerprint uses a hash Snak can't check");
        }
        let hex = parts.next().context("fingerprint has no hash")?;
        let bytes: Vec<u8> = hex
            .split(':')
            .map(|pair| u8::from_str_radix(pair, 16))
            .collect::<Result<_, _>>()
            .context("fingerprint is not colon-separated hex")?;
        let bytes = bytes
            .try_into()
            .map_err(|_| anyhow!("a SHA-256 fingerprint is 32 bytes"))?;
        Ok(Self(bytes))
    }

    /// The value for `a=fingerprint:`.
    pub fn sdp_value(&self) -> String {
        let hex: Vec<String> = self.0.iter().map(|b| format!("{b:02X}")).collect();
        format!("{FINGERPRINT_ALGORITHM} {}", hex.join(":"))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Our side of DTLS for one call: a fresh certificate and its fingerprint.
pub struct DtlsIdentity {
    certificate: DtlsCertificate,
    fingerprint: Fingerprint,
}

impl fmt::Debug for DtlsIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DtlsIdentity").finish_non_exhaustive()
    }
}

impl DtlsIdentity {
    /// A new ECDSA P-256 certificate. Takes a few milliseconds of CPU.
    pub fn generate() -> Result<Self> {
        let certificate = dimpl::certificate::generate_self_signed_certificate()
            .map_err(|e| anyhow!("cannot make a DTLS certificate: {e}"))?;
        let fingerprint = Fingerprint::of_certificate(&certificate.certificate)?;
        Ok(Self {
            certificate,
            fingerprint,
        })
    }

    pub fn fingerprint(&self) -> &Fingerprint {
        &self.fingerprint
    }
}

/// `a=setup` (RFC 4145, RFC 5763): who starts the DTLS handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setup {
    /// Either; only an offer says this.
    Actpass,
    /// Starts the handshake: the DTLS client.
    Active,
    /// Waits for it: the DTLS server.
    Passive,
    Holdconn,
}

impl Setup {
    /// What an SDP without `a=setup` means (RFC 4145), offer or answer.
    pub const WHEN_MISSING: Self = Self::Active;

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "actpass" => Some(Self::Actpass),
            "active" => Some(Self::Active),
            "passive" => Some(Self::Passive),
            "holdconn" => Some(Self::Holdconn),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Actpass => "actpass",
            Self::Active => "active",
            Self::Passive => "passive",
            Self::Holdconn => "holdconn",
        }
    }
}

/// Our side of a DTLS handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtlsRole {
    Client,
    Server,
}

impl DtlsRole {
    /// The role an answer takes for an offer's `setup`, missing meaning
    /// [`Setup::WHEN_MISSING`]. An offer that leaves it open (`actpass`)
    /// gets `current`, so a renegotiation keeps the association running,
    /// or the client role, which starts media without waiting on the far
    /// end. `None` for `holdconn`.
    pub fn answering(offered: Option<Setup>, current: Option<DtlsRole>) -> Option<Self> {
        match offered.unwrap_or(Setup::WHEN_MISSING) {
            Setup::Actpass => Some(current.unwrap_or(Self::Client)),
            Setup::Active => Some(Self::Server),
            Setup::Passive => Some(Self::Client),
            Setup::Holdconn => None,
        }
    }

    /// The offerer's role once the answer's `setup` is in, missing meaning
    /// [`Setup::WHEN_MISSING`]. An answer may not say `actpass`, so that
    /// gives `None`.
    pub fn from_answer(answered: Option<Setup>) -> Option<Self> {
        match answered.unwrap_or(Setup::WHEN_MISSING) {
            Setup::Active => Some(Self::Server),
            Setup::Passive => Some(Self::Client),
            Setup::Actpass | Setup::Holdconn => None,
        }
    }

    /// The `setup` an SDP says for this role.
    pub fn setup(self) -> Setup {
        match self {
            Self::Client => Setup::Active,
            Self::Server => Setup::Passive,
        }
    }
}

/// What one stream's DTLS handshake needs.
#[derive(Debug, Clone)]
pub struct DtlsParams {
    pub identity: Arc<DtlsIdentity>,
    /// From the far end's `a=fingerprint`; its certificate must match.
    pub remote_fingerprint: Fingerprint,
    pub role: DtlsRole,
}

/// The SRTP keys a finished handshake gave.
#[derive(Debug, Clone)]
pub(crate) struct ExportedKeys {
    pub(crate) local: SrtpKeyingMaterial,
    pub(crate) remote: SrtpKeyingMaterial,
}

/// Splits RFC 5764 4.2 keying material, `client key | server key | client
/// salt | server salt`, into ours and the peer's.
fn split_keying_material(material: &[u8], role: DtlsRole) -> Result<ExportedKeys> {
    if material.len() != EXPORTED_LEN {
        bail!("DTLS exported {} bytes of SRTP keys", material.len());
    }
    let (keys, salts) = material.split_at(2 * MASTER_KEY_LEN);
    let (client_key, server_key) = keys.split_at(MASTER_KEY_LEN);
    let (client_salt, server_salt) = salts.split_at(MASTER_SALT_LEN);
    let material = |key: &[u8], salt: &[u8]| -> Result<SrtpKeyingMaterial> {
        Ok(SrtpKeyingMaterial {
            master_key: key.try_into()?,
            master_salt: salt.try_into()?,
            tag: NO_SDES_TAG,
        })
    };
    let client = material(client_key, client_salt)?;
    let server = material(server_key, server_salt)?;
    Ok(match role {
        DtlsRole::Client => ExportedKeys {
            local: client,
            remote: server,
        },
        DtlsRole::Server => ExportedKeys {
            local: server,
            remote: client,
        },
    })
}

/// What driving an [`Association`] gave: records to send, when to come
/// back, and the keys once the handshake is done and the peer checked out.
#[derive(Default)]
pub(crate) struct Progress {
    pub(crate) send: Vec<Vec<u8>>,
    pub(crate) wake_at: Option<Instant>,
    pub(crate) keys: Option<ExportedKeys>,
}

const RECORD_HEADER_LEN: usize = 13;
const HANDSHAKE_HEADER_LEN: usize = 12;
const CONTENT_HANDSHAKE: u8 = 22;
const CLIENT_HELLO: u8 = 1;
const RANDOM_LEN: usize = 32;
/// Where a ClientHello's random starts: record header, handshake header,
/// then the two-byte client version.
const CLIENT_RANDOM_AT: usize = RECORD_HEADER_LEN + HANDSHAKE_HEADER_LEN + 2;

/// The client random of a datagram that opens with an unencrypted
/// ClientHello (epoch 0, first fragment), so a server can tell a client
/// that started over from one that sent its hello again.
pub(crate) fn client_hello_random(datagram: &[u8]) -> Option<[u8; RANDOM_LEN]> {
    let epoch_zero = datagram.get(3..5)? == [0, 0];
    let first_fragment = datagram.get(19..22)? == [0, 0, 0];
    let hello = datagram.first() == Some(&CONTENT_HANDSHAKE)
        && datagram.get(RECORD_HEADER_LEN) == Some(&CLIENT_HELLO);
    if !(epoch_zero && first_fragment && hello) {
        return None;
    }
    datagram
        .get(CLIENT_RANDOM_AT..CLIENT_RANDOM_AT + RANDOM_LEN)?
        .try_into()
        .ok()
}

/// Why an [`Association`] ended. Every failure is fatal for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The far end isn't who its SDP said: its certificate doesn't match
    /// the fingerprint, or the keys came unchecked or for another profile.
    Verification(String),
    /// The handshake itself broke. One unauthenticated record, such as a
    /// plaintext alert from the far end's address, is enough, so this is
    /// worth one more try.
    Protocol(String),
    /// The handshake ran out of [`HANDSHAKE_TIMEOUT`] or of retransmits.
    TimedOut(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Verification(reason) | Self::Protocol(reason) | Self::TimedOut(reason) => {
                f.write_str(reason)
            }
        }
    }
}

fn protocol(error: impl fmt::Display) -> Failure {
    Failure::Protocol(format!("DTLS failed: {error}"))
}

fn dimpl_failure(error: dimpl::Error) -> Failure {
    match error {
        dimpl::Error::Timeout(_) => Failure::TimedOut(format!("DTLS timed out: {error}")),
        other => protocol(other),
    }
}

fn verification(reason: impl Into<String>) -> Failure {
    Failure::Verification(reason.into())
}

/// One DTLS association on one media path.
pub(crate) struct Association {
    dtls: Dtls,
    role: DtlsRole,
    expected: Fingerprint,
    peer_checked: bool,
}

impl Association {
    pub(crate) fn new(params: &DtlsParams, now: Instant) -> Result<Self> {
        let config = Config::builder()
            .srtp_profiles(&[SrtpProfile::AES128_CM_SHA1_80])
            .handshake_timeout(HANDSHAKE_TIMEOUT)
            .build()
            .map_err(|e| anyhow!("DTLS config refused: {e}"))?;
        let certificate = params.identity.certificate.clone();
        let dtls = match params.role {
            DtlsRole::Client => {
                let mut dtls = Dtls::new_12(Arc::new(config), certificate, now);
                dtls.set_active(true);
                dtls
            }
            DtlsRole::Server => Dtls::new_auto(Arc::new(config), certificate, now),
        };
        Ok(Self {
            dtls,
            role: params.role,
            expected: params.remote_fingerprint.clone(),
            peer_checked: false,
        })
    }

    /// Starts the handshake: a client's first flight goes out.
    pub(crate) fn start(&mut self, now: Instant) -> Result<Progress, Failure> {
        self.dtls.handle_timeout(now).map_err(dimpl_failure)?;
        self.drain()
    }

    pub(crate) fn handle_packet(
        &mut self,
        packet: &[u8],
        now: Instant,
    ) -> Result<Progress, Failure> {
        self.dtls
            .handle_timeout(now)
            .and_then(|()| self.dtls.handle_packet(packet))
            .map_err(dimpl_failure)?;
        self.drain()
    }

    pub(crate) fn handle_timeout(&mut self, now: Instant) -> Result<Progress, Failure> {
        self.dtls.handle_timeout(now).map_err(dimpl_failure)?;
        self.drain()
    }

    fn drain(&mut self) -> Result<Progress, Failure> {
        let mut progress = Progress::default();
        let mut buf = vec![0u8; POLL_BUFFER_LEN];
        loop {
            match self.dtls.poll_output(&mut buf) {
                Output::Packet(packet) => progress.send.push(packet.to_vec()),
                Output::BufferTooSmall { needed } => buf.resize(needed, 0),
                Output::Timeout(at) => {
                    progress.wake_at = Some(at);
                    return Ok(progress);
                }
                Output::PeerCert(der) => {
                    let presented = Fingerprint::of_certificate(der)
                        .map_err(|e| verification(e.to_string()))?;
                    if presented != self.expected {
                        return Err(verification(
                            "the far end's DTLS certificate doesn't match its fingerprint",
                        ));
                    }
                    self.peer_checked = true;
                }
                Output::KeyingMaterial(material, profile) => {
                    if !self.peer_checked {
                        return Err(verification(
                            "DTLS gave keys before the far end's certificate was checked",
                        ));
                    }
                    if profile != SrtpProfile::AES128_CM_SHA1_80 {
                        return Err(verification(
                            "DTLS agreed on an SRTP profile Snak doesn't speak",
                        ));
                    }
                    progress.keys = Some(
                        split_keying_material(&material, self.role)
                            .map_err(|e| verification(e.to_string()))?,
                    );
                }
                Output::CloseNotify => return Err(protocol("the far end closed DTLS")),
                _ => {}
            }
        }
    }
}

/// A DTLS 1.2 plaintext fatal alert (handshake failure) in epoch 0, as
/// anyone who can send from the far end's address could forge one.
#[cfg(test)]
pub(crate) const FORGED_ALERT: [u8; 15] = [21, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 2, 40];

#[cfg(test)]
mod tests {
    use super::*;

    fn params(ours: &Arc<DtlsIdentity>, theirs: &DtlsIdentity, role: DtlsRole) -> DtlsParams {
        DtlsParams {
            identity: ours.clone(),
            remote_fingerprint: theirs.fingerprint().clone(),
            role,
        }
    }

    /// Runs two associations against each other in memory until both have
    /// keys or one fails.
    fn handshake(
        a: &mut Association,
        b: &mut Association,
    ) -> Result<(ExportedKeys, ExportedKeys), Failure> {
        let mut now = Instant::now();
        let mut to_b = a.start(now)?.send;
        let mut to_a = b.start(now)?.send;
        let (mut keys_a, mut keys_b) = (None, None);
        for _ in 0..50 {
            now += Duration::from_millis(10);
            for packet in std::mem::take(&mut to_b) {
                let progress = b.handle_packet(&packet, now)?;
                to_a.extend(progress.send);
                keys_b = keys_b.or(progress.keys);
            }
            for packet in std::mem::take(&mut to_a) {
                let progress = a.handle_packet(&packet, now)?;
                to_b.extend(progress.send);
                keys_a = keys_a.or(progress.keys);
            }
            if let (Some(a), Some(b)) = (&keys_a, &keys_b) {
                return Ok((a.clone(), b.clone()));
            }
        }
        Err(Failure::Protocol("the handshake never finished".into()))
    }

    fn identity() -> Arc<DtlsIdentity> {
        Arc::new(DtlsIdentity::generate().expect("certificate"))
    }

    #[test]
    fn a_handshake_gives_each_side_the_others_keys_in_either_role() {
        let (one, two) = (identity(), identity());
        for (role_one, role_two) in [
            (DtlsRole::Client, DtlsRole::Server),
            (DtlsRole::Server, DtlsRole::Client),
        ] {
            let now = Instant::now();
            let mut a = Association::new(&params(&one, &two, role_one), now).expect("a");
            let mut b = Association::new(&params(&two, &one, role_two), now).expect("b");
            let (keys_a, keys_b) = handshake(&mut a, &mut b).expect("handshake");
            assert_eq!(keys_a.local.master_key, keys_b.remote.master_key);
            assert_eq!(keys_a.local.master_salt, keys_b.remote.master_salt);
            assert_eq!(keys_a.remote.master_key, keys_b.local.master_key);
            assert_ne!(keys_a.local.master_key, keys_a.remote.master_key);
        }
    }

    #[test]
    fn a_certificate_that_does_not_match_the_offered_fingerprint_fails_the_handshake() {
        let (one, two, stranger) = (identity(), identity(), identity());
        let now = Instant::now();
        let mut a = Association::new(&params(&one, &stranger, DtlsRole::Client), now).expect("a");
        let mut b = Association::new(&params(&two, &one, DtlsRole::Server), now).expect("b");
        let error = handshake(&mut a, &mut b).expect_err("mismatch");
        assert!(matches!(&error, Failure::Verification(_)), "{error}");
        assert!(error.to_string().contains("fingerprint"), "{error}");
    }

    #[test]
    fn a_client_hello_is_told_apart_by_its_random() {
        let (one, two) = (identity(), identity());
        let now = Instant::now();
        let hello = |identity: &Arc<DtlsIdentity>| {
            let mut client =
                Association::new(&params(identity, &two, DtlsRole::Client), now).expect("client");
            client.start(now).expect("starts").send.remove(0)
        };
        let (first, again) = (hello(&one), hello(&one));
        let random = client_hello_random(&first).expect("a ClientHello");
        assert_ne!(Some(random), client_hello_random(&again));
        assert_eq!(client_hello_random(&FORGED_ALERT), None);
        assert_eq!(client_hello_random(&first[..20]), None);
    }

    #[test]
    fn an_unanswered_handshake_times_out_within_the_handshake_timeout() {
        let (one, two) = (identity(), identity());
        let now = Instant::now();
        let mut a = Association::new(&params(&one, &two, DtlsRole::Client), now).expect("a");
        a.start(now).expect("starts");
        let mut at = now;
        let failure = loop {
            at += Duration::from_millis(500);
            if let Err(failure) = a.handle_timeout(at) {
                break failure;
            }
            assert!(at - now <= HANDSHAKE_TIMEOUT * 2, "never timed out");
        };
        assert!(matches!(failure, Failure::TimedOut(_)), "{failure:?}");
        assert!(at - now <= HANDSHAKE_TIMEOUT + Duration::from_secs(1));
    }

    #[test]
    fn one_forged_alert_mid_handshake_breaks_an_association() {
        let (one, two) = (identity(), identity());
        let now = Instant::now();
        let mut a = Association::new(&params(&one, &two, DtlsRole::Client), now).expect("a");
        let mut b = Association::new(&params(&two, &one, DtlsRole::Server), now).expect("b");
        let hello = a.start(now).expect("a starts").send;
        let mut reply = Vec::new();
        for record in hello {
            reply.extend(b.handle_packet(&record, now).expect("b reads").send);
        }
        let mut broke = None;
        for record in reply.iter().map(Vec::as_slice).chain([&FORGED_ALERT[..]]) {
            if let Err(failure) = a.handle_packet(record, now) {
                broke = Some(failure);
                break;
            }
        }
        assert!(
            matches!(broke, Some(Failure::Protocol(_))),
            "a forged alert is fatal to the association, so the session retries: {broke:?}"
        );
    }

    #[test]
    fn a_fingerprint_reads_back_from_its_sdp_value() {
        let one = identity();
        let value = one.fingerprint().sdp_value();
        assert!(value.starts_with("sha-256 "));
        assert_eq!(
            Fingerprint::parse(&value).expect("parses"),
            *one.fingerprint()
        );
        assert_eq!(
            Fingerprint::parse(&value.to_lowercase().replacen("sha-256", "SHA-256", 1))
                .expect("case doesn't matter"),
            *one.fingerprint()
        );
        assert!(Fingerprint::parse("sha-1 AA:BB").is_err());
        assert!(Fingerprint::parse("sha-256 AA:BB").is_err());
        assert!(Fingerprint::parse("sha-256 zz").is_err());
    }

    #[test]
    fn the_answer_role_follows_the_offered_setup_and_keeps_a_running_one() {
        use DtlsRole::{Client, Server};
        let answering = DtlsRole::answering;
        assert_eq!(answering(Some(Setup::Actpass), None), Some(Client));
        assert_eq!(answering(Some(Setup::Actpass), Some(Server)), Some(Server));
        assert_eq!(answering(Some(Setup::Active), Some(Client)), Some(Server));
        assert_eq!(answering(Some(Setup::Passive), None), Some(Client));
        assert_eq!(answering(Some(Setup::Holdconn), None), None);
        assert_eq!(
            answering(None, None),
            Some(Server),
            "an offer without a=setup is active (RFC 4145)"
        );
        assert_eq!(DtlsRole::from_answer(Some(Setup::Active)), Some(Server));
        assert_eq!(DtlsRole::from_answer(Some(Setup::Passive)), Some(Client));
        assert_eq!(DtlsRole::from_answer(Some(Setup::Actpass)), None);
        assert_eq!(DtlsRole::from_answer(None), Some(Server));
        assert_eq!(Client.setup(), Setup::Active);
        assert_eq!(Server.setup(), Setup::Passive);
    }

    #[test]
    fn exported_keying_material_splits_by_role() {
        let material: Vec<u8> = (0..EXPORTED_LEN as u8).collect();
        let client = split_keying_material(&material, DtlsRole::Client).expect("client");
        assert_eq!(client.local.master_key[0], 0);
        assert_eq!(client.remote.master_key[0], 16);
        assert_eq!(client.local.master_salt[0], 32);
        assert_eq!(client.remote.master_salt[0], 46);
        let server = split_keying_material(&material, DtlsRole::Server).expect("server");
        assert_eq!(server.local.master_key, client.remote.master_key);
        assert!(split_keying_material(&material[1..], DtlsRole::Client).is_err());
    }
}
