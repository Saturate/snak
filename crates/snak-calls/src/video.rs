// Ported from ost (https://github.com/eisbaw/ost, src/calling/video.rs at 0892144),
// MIT licensed; ost's notice is in LICENSE-ost next to this crate's Cargo.toml.

//! Video constants SDP needs. ost's video pipeline comes later (#68).

pub const VIDEO_SSRC_RANGE_SIZE: u32 = 100;

/// Generate a random SSRC via OS CSPRNG.
pub fn generate_ssrc() -> u32 {
    let mut buf = [0u8; 4];
    getrandom::fill(&mut buf).expect("OS CSPRNG failed");
    u32::from_be_bytes(buf)
}
