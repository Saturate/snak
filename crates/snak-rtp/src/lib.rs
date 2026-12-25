//! Wire formats for calls: RTP and RTCP packets, SRTP and SRTCP
//! protection, and H.264 RTP payloading. Pure functions over bytes; no
//! sockets, no service knowledge.

pub mod rtcp;
pub mod rtp;
pub mod srtp;
pub mod video;
