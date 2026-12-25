//! The media half of calls: a running media session over ICE with SRTP
//! audio and video, and the SDP that sets it up. The wire formats live in `snak-rtp`, connectivity in
//! `snak-ice` and devices and codecs in `snak-media`; they are re-exported
//! here under their old paths. No accounts or tokens live here; the
//! service's signalling (for Teams, `snak-teams` with its `calls` feature)
//! drives this crate. Where it fits is in `docs/decisions/0001-calls.md`.

pub mod dtls;
pub mod media;
pub mod sdp;

pub use snak_ice::{ice, stun, turn};
#[cfg(feature = "camera")]
pub use snak_media::camera;
#[cfg(feature = "devices")]
pub use snak_media::devices;
#[cfg(feature = "h264")]
pub use snak_media::{decode, encode};
pub use snak_rtp::{rtcp, rtp, srtp, video};
