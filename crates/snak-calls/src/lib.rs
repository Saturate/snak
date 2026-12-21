//! The media half of calls: session descriptions, RTP and RTCP, SRTP, ICE
//! and TURN, and audio and video. No accounts or tokens live here; the
//! service's signalling (for Teams, `snak-teams` with its `calls` feature)
//! drives this crate. Where it fits is in `docs/decisions/0001-calls.md`.

#[cfg(feature = "h264")]
pub mod decode;
#[cfg(feature = "devices")]
pub mod devices;
pub mod ice;
pub mod media;
#[cfg_attr(
    not(feature = "devices"),
    allow(dead_code, reason = "only the cpal devices use it")
)]
mod resample;
pub mod rtcp;
pub mod rtp;
pub mod sdp;
pub mod srtp;
pub mod stun;
pub mod turn;
pub mod video;
