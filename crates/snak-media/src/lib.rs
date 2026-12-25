//! Audio and video for calls. The traits a media session pulls frames
//! from and pushes frames to, simple sources and sinks, and (behind
//! features) microphone and speakers through cpal with echo cancellation
//! and an H.264 decoder.
//! Audio is 20 ms frames of 8 kHz mono `i16`.

use snak_rtp::rtp;
use snak_rtp::video::AccessUnit;

#[cfg(feature = "h264")]
pub mod decode;
#[cfg(feature = "devices")]
pub mod devices;
#[cfg(feature = "processing")]
#[cfg_attr(
    not(feature = "devices"),
    allow(dead_code, reason = "only the cpal devices use it")
)]
mod processing;
#[cfg_attr(
    not(feature = "devices"),
    allow(dead_code, reason = "only the cpal devices and processing use it")
)]
mod resample;
#[cfg(feature = "devices")]
mod supervise;

/// The audio sample rate every source and sink uses.
pub const SAMPLE_RATE_HZ: f64 = 8000.0;

/// Gives the send loop one 20 ms frame (160 samples at 8 kHz) per tick.
/// `None` sends silence for that tick. Called on the runtime, so it must
/// not block.
pub trait AudioSource: Send + 'static {
    fn next_frame(&mut self) -> Option<Vec<i16>>;
}

/// Receives each decoded 20 ms frame. Called on the runtime, so it must
/// not block; drop frames rather than wait.
pub trait AudioSink: Send + 'static {
    fn play(&mut self, frame: Vec<i16>);
}

/// Sends nothing but silence.
#[derive(Debug, Default)]
pub struct SilenceSource;

impl AudioSource for SilenceSource {
    fn next_frame(&mut self) -> Option<Vec<i16>> {
        None
    }
}

/// A sine tone, for checking a call without a microphone.
#[derive(Debug, Clone)]
pub struct ToneSource {
    phase: f64,
    step: f64,
    amplitude: f64,
}

impl ToneSource {
    pub const DEFAULT_FREQUENCY_HZ: f64 = 1000.0;
    const AMPLITUDE: f64 = 0.8 * i16::MAX as f64;

    pub fn new(frequency_hz: f64) -> Self {
        Self {
            phase: 0.0,
            step: std::f64::consts::TAU * frequency_hz / SAMPLE_RATE_HZ,
            amplitude: Self::AMPLITUDE,
        }
    }
}

impl Default for ToneSource {
    fn default() -> Self {
        Self::new(Self::DEFAULT_FREQUENCY_HZ)
    }
}

impl AudioSource for ToneSource {
    fn next_frame(&mut self) -> Option<Vec<i16>> {
        let frame = (0..rtp::SAMPLES_PER_PACKET)
            .map(|_| {
                let sample = (self.phase.sin() * self.amplitude) as i16;
                self.phase = (self.phase + self.step) % std::f64::consts::TAU;
                sample
            })
            .collect();
        Some(frame)
    }
}

/// Hands frames to a channel; frames are dropped when the reader falls
/// behind.
#[derive(Debug)]
pub struct ChannelSink {
    tx: tokio::sync::mpsc::Sender<Vec<i16>>,
}

impl ChannelSink {
    pub fn new(capacity: usize) -> (Self, tokio::sync::mpsc::Receiver<Vec<i16>>) {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity);
        (Self { tx }, rx)
    }
}

impl AudioSink for ChannelSink {
    fn play(&mut self, frame: Vec<i16>) {
        let _ = self.tx.try_send(frame);
    }
}

/// Discards what it hears.
#[derive(Debug, Default)]
pub struct NullSink;

impl AudioSink for NullSink {
    fn play(&mut self, _frame: Vec<i16>) {}
}

/// One encoded frame for the video send loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// NAL units behind 3- or 4-byte start codes (Annex B).
    pub annex_b: Vec<u8>,
    /// 90 kHz RTP timestamp; [`snak_rtp::video::VideoClock`] gives one.
    pub timestamp: u32,
}

/// Gives the send loop encoded frames. Polled every 10 ms; `None` means no
/// frame is ready yet. Called on the runtime, so it must not block.
pub trait VideoSource: Send + 'static {
    fn next_access_unit(&mut self) -> Option<VideoFrame>;
    /// The peer lost data or can't decode: make the next frame a keyframe.
    fn request_keyframe(&mut self);
}

/// Receives each complete access unit a decoder can start from or continue
/// with. Called on the runtime, so it must not block; drop frames rather
/// than wait.
pub trait VideoSink: Send + 'static {
    fn show(&mut self, unit: AccessUnit);
}
