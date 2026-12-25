//! Audio and video for calls. The traits a media session pulls frames
//! from and pushes frames to, simple sources and sinks, and (behind
//! features) microphone and speakers through cpal with echo cancellation,
//! an H.264 decoder and encoder, and the camera through nokhwa. Audio is
//! 20 ms frames of 8 kHz mono `i16`.

use std::sync::{Arc, Mutex, MutexGuard};

use snak_rtp::rtp;
use snak_rtp::video::AccessUnit;

#[cfg(feature = "camera")]
pub mod camera;
#[cfg(feature = "h264")]
pub mod decode;
#[cfg(feature = "devices")]
pub mod devices;
#[cfg(feature = "h264")]
pub mod encode;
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

/// Device names for showing and choosing: the system's name, with " (2)",
/// " (3)" after later devices of the same name, in the order the system
/// lists them, so two identical headsets can be told apart and each picked.
/// Unnamed devices are left out.
#[cfg(any(feature = "devices", feature = "camera"))]
pub(crate) fn labelled<D>(
    devices: impl IntoIterator<Item = (Option<String>, D)>,
) -> Vec<(String, D)> {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut labelled = Vec::new();
    for (name, device) in devices {
        let Some(name) = name.filter(|n| !n.is_empty()) else {
            continue;
        };
        let count = seen.entry(name.clone()).or_insert(0);
        *count += 1;
        let label = if *count == 1 {
            name
        } else {
            format!("{name} ({count})")
        };
        labelled.push((label, device));
    }
    labelled
}

/// The device labelled `wanted` by [`labelled`], if there is one.
#[cfg(any(feature = "devices", feature = "camera"))]
pub(crate) fn find_labelled<D>(
    devices: impl IntoIterator<Item = (Option<String>, D)>,
    wanted: &str,
) -> Option<D> {
    labelled(devices)
        .into_iter()
        .find(|(label, _)| label == wanted)
        .map(|(_, device)| device)
}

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

/// Swaps the video a running session sends, such as a camera turned on and
/// off mid-call. The session holds the [`SwitchedSource`]; while the
/// switch is empty it sends nothing.
pub struct VideoSwitch<S> {
    current: Arc<Mutex<Option<S>>>,
}

impl<S> Clone for VideoSwitch<S> {
    fn clone(&self) -> Self {
        Self {
            current: self.current.clone(),
        }
    }
}

impl<S> Default for VideoSwitch<S> {
    fn default() -> Self {
        Self {
            current: Arc::new(Mutex::new(None)),
        }
    }
}

impl<S: VideoSource> VideoSwitch<S> {
    /// The source to hand the session.
    pub fn source(&self) -> SwitchedSource<S> {
        SwitchedSource {
            current: self.current.clone(),
        }
    }

    /// Puts `source` in place (or empties the switch) and returns what was
    /// there, so the caller drops it outside the lock.
    pub fn replace(&self, source: Option<S>) -> Option<S> {
        std::mem::replace(&mut *lock(&self.current), source)
    }

    pub fn is_on(&self) -> bool {
        lock(&self.current).is_some()
    }

    /// Looks at the current source, if there is one.
    pub fn inspect<R>(&self, f: impl FnOnce(&S) -> R) -> Option<R> {
        lock(&self.current).as_ref().map(f)
    }
}

/// The session's end of a [`VideoSwitch`].
pub struct SwitchedSource<S> {
    current: Arc<Mutex<Option<S>>>,
}

impl<S: VideoSource> VideoSource for SwitchedSource<S> {
    fn next_access_unit(&mut self) -> Option<VideoFrame> {
        lock(&self.current).as_mut()?.next_access_unit()
    }

    fn request_keyframe(&mut self) {
        if let Some(source) = lock(&self.current).as_mut() {
            source.request_keyframe();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Counting {
        frames: u32,
        keyframes: u32,
    }

    impl VideoSource for Counting {
        fn next_access_unit(&mut self) -> Option<VideoFrame> {
            self.frames += 1;
            Some(VideoFrame {
                annex_b: vec![0, 0, 0, 1, 0x65],
                timestamp: self.frames,
            })
        }

        fn request_keyframe(&mut self) {
            self.keyframes += 1;
        }
    }

    #[cfg(any(feature = "devices", feature = "camera"))]
    #[test]
    fn devices_with_the_same_name_are_numbered_in_order() {
        let devices = [
            (Some("USB Headset".to_string()), 1),
            (Some("Built-in".to_string()), 2),
            (None, 3),
            (Some(String::new()), 4),
            (Some("USB Headset".to_string()), 5),
        ];
        let labels: Vec<(String, i32)> = labelled(devices.clone());
        assert_eq!(
            labels,
            [
                ("USB Headset".to_string(), 1),
                ("Built-in".to_string(), 2),
                ("USB Headset (2)".to_string(), 5)
            ]
        );
        assert_eq!(find_labelled(devices.clone(), "USB Headset (2)"), Some(5));
        assert_eq!(find_labelled(devices.clone(), "USB Headset"), Some(1));
        assert_eq!(find_labelled(devices.clone(), "USB"), None);
    }

    #[test]
    fn an_empty_switch_sends_nothing() {
        let switch = VideoSwitch::<Counting>::default();
        let mut source = switch.source();
        assert!(source.next_access_unit().is_none());
        source.request_keyframe();
        assert!(!switch.is_on());
    }

    #[test]
    fn the_session_follows_what_the_switch_holds() {
        let switch = VideoSwitch::default();
        let mut source = switch.source();
        assert!(switch.replace(Some(Counting::default())).is_none());
        assert!(switch.is_on());
        assert_eq!(source.next_access_unit().map(|f| f.timestamp), Some(1));
        source.request_keyframe();
        assert_eq!(switch.inspect(|c| c.keyframes), Some(1));
        let old = switch.replace(None).expect("the camera that was on");
        assert_eq!(old.frames, 1);
        assert!(source.next_access_unit().is_none());
    }
}
