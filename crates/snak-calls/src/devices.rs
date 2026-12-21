//! The default microphone and speaker through cpal, converted to and from
//! the call's 8 kHz mono. Each device runs on its own thread because cpal
//! streams can't move between threads.

use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use anyhow::{Context as _, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};

use crate::media::{AudioSink, AudioSource, SAMPLE_RATE_HZ};
use crate::resample::{
    CAPTURE_LIMIT, Decimator, MICROPHONE_BUFFER, PlayoutBuffer, SPEAKER_BUFFER, Upsampler,
    take_frame, to_i16, trim,
};

/// The default input device, captured into 20 ms frames.
pub struct Microphone {
    samples: Arc<Mutex<VecDeque<i16>>>,
    _device: DeviceThread,
}

impl Microphone {
    pub fn open() -> anyhow::Result<Self> {
        let samples = Arc::new(Mutex::new(VecDeque::new()));
        let shared = samples.clone();
        let device = DeviceThread::spawn(move || {
            let device = cpal::default_host()
                .default_input_device()
                .ok_or_else(|| anyhow!("no microphone"))?;
            let config = device.default_input_config().context("microphone config")?;
            match config.sample_format() {
                SampleFormat::F32 => capture::<f32>(&device, config.into(), shared),
                SampleFormat::I16 => capture::<i16>(&device, config.into(), shared),
                SampleFormat::I32 => capture::<i32>(&device, config.into(), shared),
                SampleFormat::U16 => capture::<u16>(&device, config.into(), shared),
                other => bail!("unsupported microphone format {other:?}"),
            }
        })?;
        Ok(Self {
            samples,
            _device: device,
        })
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
    _device: DeviceThread,
}

impl Speaker {
    pub fn open() -> anyhow::Result<Self> {
        let samples = Arc::new(Mutex::new(PlayoutBuffer::default()));
        let shared = samples.clone();
        let device = DeviceThread::spawn(move || {
            let device = cpal::default_host()
                .default_output_device()
                .ok_or_else(|| anyhow!("no speaker"))?;
            let config = device.default_output_config().context("speaker config")?;
            match config.sample_format() {
                SampleFormat::F32 => playback::<f32>(&device, config.into(), shared),
                SampleFormat::I16 => playback::<i16>(&device, config.into(), shared),
                SampleFormat::I32 => playback::<i32>(&device, config.into(), shared),
                SampleFormat::U16 => playback::<u16>(&device, config.into(), shared),
                other => bail!("unsupported speaker format {other:?}"),
            }
        })?;
        Ok(Self {
            samples,
            _device: device,
        })
    }
}

impl AudioSink for Speaker {
    fn play(&mut self, frame: Vec<i16>) {
        lock(&self.samples).push(&frame, SPEAKER_BUFFER);
    }
}

fn capture<T>(
    device: &cpal::Device,
    config: StreamConfig,
    samples: Arc<Mutex<VecDeque<i16>>>,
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
            let mut samples = lock(&samples);
            for frame in data.chunks(channels) {
                let mono =
                    frame.iter().map(|s| s.to_sample::<f32>()).sum::<f32>() / frame.len() as f32;
                if let Some(sample) = decimator.push(mono) {
                    samples.push_back(to_i16(sample));
                }
            }
            trim(&mut samples, CAPTURE_LIMIT);
        },
        |_| {},
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

fn playback<T>(
    device: &cpal::Device,
    config: StreamConfig,
    samples: Arc<Mutex<PlayoutBuffer>>,
) -> anyhow::Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels.max(1));
    let mut upsampler = Upsampler::new(SAMPLE_RATE_HZ, f64::from(config.sample_rate));
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            let mut samples = lock(&samples);
            for frame in data.chunks_mut(channels) {
                let value = upsampler.next(|| {
                    samples
                        .pop()
                        .map_or(0.0, |s| f32::from(s) / f32::from(i16::MAX))
                });
                frame.fill(T::from_sample(value));
            }
        },
        |_| {},
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

/// Keeps a device's stream alive on a thread of its own until dropped.
struct DeviceThread {
    stop: Option<mpsc::Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl DeviceThread {
    fn spawn(
        open: impl FnOnce() -> anyhow::Result<Stream> + Send + 'static,
    ) -> anyhow::Result<Self> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle =
            thread::Builder::new()
                .name("snak-audio".into())
                .spawn(move || match open() {
                    Ok(stream) => {
                        let _ = ready_tx.send(Ok(()));
                        let _ = stop_rx.recv();
                        drop(stream);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("audio thread ended"))??;
        Ok(Self {
            stop: Some(stop_tx),
            handle: Some(handle),
        })
    }
}

impl Drop for DeviceThread {
    fn drop(&mut self) {
        self.stop.take();
        self.handle.take();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
