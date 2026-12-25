//! The default microphone and speaker through cpal, converted to and from
//! the call's 8 kHz mono. Each device runs on its own thread because cpal
//! streams can't move between threads, and is reopened on the current
//! default device when its stream fails. The microphone runs through echo
//! cancellation against what the speaker played, and noise suppression.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context as _, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};

use crate::processing::CaptureProcessor;
pub use crate::processing::EchoReference;
use crate::resample::{
    CAPTURE_LIMIT, Decimator, MICROPHONE_BUFFER, PlayoutBuffer, SPEAKER_BUFFER, Upsampler,
    take_frame, to_i16, trim,
};
use crate::supervise::{DeviceThread, Faults, REOPEN_BACKOFF};
use crate::{AudioSink, AudioSource, SAMPLE_RATE_HZ};

/// Room for the 8 kHz samples one speaker callback plays, so recording
/// them for the echo canceller doesn't allocate after the first callbacks.
const PLAYED_CAPACITY: usize = 1024;

/// The default input device, captured into 20 ms frames.
pub struct Microphone {
    samples: Arc<Mutex<VecDeque<i16>>>,
    device: DeviceThread,
}

impl Microphone {
    /// Opens the default input device. `echo` should be the one given to
    /// the call's [`Speaker`], so what it plays is cancelled.
    pub fn open(echo: EchoReference) -> anyhow::Result<Self> {
        let samples = Arc::new(Mutex::new(VecDeque::new()));
        let shared = samples.clone();
        let device = DeviceThread::spawn("microphone", &REOPEN_BACKOFF, move |faults| {
            open_microphone(&shared, &echo, faults)
        })?;
        Ok(Self { samples, device })
    }

    /// The device failed and could not be reopened; nothing more will come.
    pub fn is_lost(&self) -> bool {
        self.device.is_lost()
    }
}

impl AudioSource for Microphone {
    fn next_frame(&mut self) -> Option<Vec<i16>> {
        let mut samples = lock(&self.samples);
        trim(&mut samples, MICROPHONE_BUFFER);
        take_frame(&mut samples)
    }
}

/// The default output device, playing 20 ms frames as they arrive.
pub struct Speaker {
    samples: Arc<Mutex<PlayoutBuffer>>,
    device: DeviceThread,
}

impl Speaker {
    /// Opens the default output device and records what it plays into
    /// `echo` for the microphone's echo canceller.
    pub fn open(echo: EchoReference) -> anyhow::Result<Self> {
        let samples = Arc::new(Mutex::new(PlayoutBuffer::default()));
        let shared = samples.clone();
        let device = DeviceThread::spawn("speaker", &REOPEN_BACKOFF, move |faults| {
            open_speaker(&shared, &echo, faults)
        })?;
        Ok(Self { samples, device })
    }

    /// The device failed and could not be reopened; nothing more will play.
    pub fn is_lost(&self) -> bool {
        self.device.is_lost()
    }
}

impl AudioSink for Speaker {
    fn play(&mut self, frame: Vec<i16>) {
        lock(&self.samples).push(&frame, SPEAKER_BUFFER);
    }
}

fn open_microphone(
    samples: &Arc<Mutex<VecDeque<i16>>>,
    echo: &EchoReference,
    faults: Faults,
) -> anyhow::Result<Stream> {
    let device = cpal::default_host()
        .default_input_device()
        .ok_or_else(|| anyhow!("no microphone"))?;
    let config = device.default_input_config().context("microphone config")?;
    log_opened("microphone", &device, &config);
    let processor = CaptureProcessor::new(echo.clone());
    let samples = samples.clone();
    match config.sample_format() {
        SampleFormat::F32 => capture::<f32>(&device, config.into(), samples, processor, faults),
        SampleFormat::I16 => capture::<i16>(&device, config.into(), samples, processor, faults),
        SampleFormat::I32 => capture::<i32>(&device, config.into(), samples, processor, faults),
        SampleFormat::U16 => capture::<u16>(&device, config.into(), samples, processor, faults),
        other => bail!("unsupported microphone format {other:?}"),
    }
}

fn open_speaker(
    samples: &Arc<Mutex<PlayoutBuffer>>,
    echo: &EchoReference,
    faults: Faults,
) -> anyhow::Result<Stream> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| anyhow!("no speaker"))?;
    let config = device.default_output_config().context("speaker config")?;
    log_opened("speaker", &device, &config);
    let samples = samples.clone();
    let echo = echo.clone();
    match config.sample_format() {
        SampleFormat::F32 => playback::<f32>(&device, config.into(), samples, echo, faults),
        SampleFormat::I16 => playback::<i16>(&device, config.into(), samples, echo, faults),
        SampleFormat::I32 => playback::<i32>(&device, config.into(), samples, echo, faults),
        SampleFormat::U16 => playback::<u16>(&device, config.into(), samples, echo, faults),
        other => bail!("unsupported speaker format {other:?}"),
    }
}

fn log_opened(what: &str, device: &cpal::Device, config: &cpal::SupportedStreamConfig) {
    let name = device
        .description()
        .map(|d| d.name().to_owned())
        .unwrap_or_default();
    tracing::info!(
        device = what,
        name,
        rate = config.sample_rate(),
        channels = config.channels(),
        "audio: opened"
    );
}

fn capture<T>(
    device: &cpal::Device,
    config: StreamConfig,
    samples: Arc<Mutex<VecDeque<i16>>>,
    mut processor: CaptureProcessor,
    faults: Faults,
) -> anyhow::Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels.max(1));
    let mut decimator = Decimator::new(f64::from(config.sample_rate), SAMPLE_RATE_HZ);
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _| {
            for frame in data.chunks(channels) {
                let mono =
                    frame.iter().map(|s| s.to_sample::<f32>()).sum::<f32>() / frame.len() as f32;
                let Some(sample) = decimator.push(mono) else {
                    continue;
                };
                if let Some(chunk) = processor.push(sample) {
                    let mut samples = lock(&samples);
                    samples.extend(chunk.iter().map(|s| to_i16(*s)));
                    trim(&mut samples, CAPTURE_LIMIT);
                }
            }
        },
        move |error| on_error("microphone", &error, &faults),
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

fn playback<T>(
    device: &cpal::Device,
    config: StreamConfig,
    samples: Arc<Mutex<PlayoutBuffer>>,
    echo: EchoReference,
    faults: Faults,
) -> anyhow::Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels.max(1));
    let mut upsampler = Upsampler::new(SAMPLE_RATE_HZ, f64::from(config.sample_rate));
    let mut played = Vec::with_capacity(PLAYED_CAPACITY);
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            played.clear();
            {
                let mut samples = lock(&samples);
                for frame in data.chunks_mut(channels) {
                    let value = upsampler.next(|| {
                        let sample = samples
                            .pop()
                            .map_or(0.0, |s| f32::from(s) / f32::from(i16::MAX));
                        played.push(sample);
                        sample
                    });
                    frame.fill(T::from_sample(value));
                }
            }
            echo.record(&played);
        },
        move |error| on_error("speaker", &error, &faults),
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

fn on_error(what: &'static str, error: &cpal::Error, faults: &Faults) {
    if needs_reopen(error.kind()) {
        tracing::warn!(device = what, %error, "audio: stream failed");
        faults.report();
    } else {
        tracing::debug!(device = what, %error, "audio: stream glitch");
    }
}

/// Whether a stream error leaves the stream dead. Glitches, a refused
/// realtime priority and a route change cpal already followed don't.
fn needs_reopen(kind: ErrorKind) -> bool {
    !matches!(
        kind,
        ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied
    )
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unplugged_or_invalidated_device_is_reopened() {
        assert!(needs_reopen(ErrorKind::DeviceNotAvailable));
        assert!(needs_reopen(ErrorKind::StreamInvalidated));
        assert!(needs_reopen(ErrorKind::BackendError));
    }

    #[test]
    fn glitches_and_followed_route_changes_keep_the_stream() {
        assert!(!needs_reopen(ErrorKind::Xrun));
        assert!(!needs_reopen(ErrorKind::DeviceChanged));
        assert!(!needs_reopen(ErrorKind::RealtimeDenied));
    }
}
