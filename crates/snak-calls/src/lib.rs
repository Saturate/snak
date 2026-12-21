//! The media half of calls: session descriptions, RTP and RTCP, SRTP, ICE
//! and TURN, and audio and video. No accounts or tokens live here; the
//! service's signalling (for Teams, `snak-teams` with its `calls` feature)
//! drives this crate. Where it fits is in `docs/decisions/0001-calls.md`.

pub mod ice;
pub mod media;
pub mod rtcp;
pub mod rtp;
pub mod sdp;
pub mod srtp;
pub mod stun;
pub mod turn;
pub mod video;
