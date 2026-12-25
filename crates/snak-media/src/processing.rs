//! Echo cancellation and noise suppression for the microphone, through
//! sonora (a Rust port of WebRTC's audio processing). Runs on the call's
//! 8 kHz samples in 10 ms chunks; sonora works internally at 16 kHz.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use sonora::config::{EchoCanceller, NoiseSuppression};
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::resample::trim;

/// Samples in one 10 ms chunk at 8 kHz, the unit sonora processes.
pub(crate) const CHUNK: usize = 80;
/// How much of what the speaker played may wait for the microphone. The
/// echo canceller needs the reference to reach it no later than the echo
/// does, so this stays below the usual output plus input latency while
/// leaving room for the two devices' callbacks not lining up.
pub(crate) const REFERENCE_BUFFER: usize = 3 * CHUNK;

const STREAM: StreamConfig = StreamConfig::new(8_000, 1);

/// What the speaker actually played, for the microphone's echo canceller.
/// Clones share one buffer; give the same one to the speaker and the
/// microphone of a call.
#[derive(Clone, Default)]
pub struct EchoReference {
    samples: Arc<Mutex<VecDeque<f32>>>,
}

impl EchoReference {
    pub(crate) fn record(&self, played: &[f32]) {
        let mut samples = self.lock();
        samples.extend(played);
        trim(&mut samples, REFERENCE_BUFFER);
    }

    fn take_chunk(&self, out: &mut [f32; CHUNK]) {
        let mut samples = self.lock();
        let available = samples.len().min(CHUNK);
        for (slot, sample) in out.iter_mut().zip(samples.drain(..available)) {
            *slot = sample;
        }
        out[available..].fill(0.0);
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<f32>> {
        self.samples.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Cleans up captured 8 kHz samples: removes what the speaker played and
/// steady background noise. Fixed-size buffers only, so it can run in the
/// capture callback.
pub(crate) struct CaptureProcessor {
    apm: AudioProcessing,
    reference: EchoReference,
    capture: [f32; CHUNK],
    filled: usize,
    render: [f32; CHUNK],
    render_out: [f32; CHUNK],
    out: [f32; CHUNK],
}

impl CaptureProcessor {
    pub(crate) fn new(reference: EchoReference) -> Self {
        let config = Config {
            echo_canceller: Some(EchoCanceller::default()),
            noise_suppression: Some(NoiseSuppression::default()),
            ..Config::default()
        };
        let apm = AudioProcessing::builder()
            .config(config)
            .capture_config(STREAM)
            .render_config(STREAM)
            .build();
        Self {
            apm,
            reference,
            capture: [0.0; CHUNK],
            filled: 0,
            render: [0.0; CHUNK],
            render_out: [0.0; CHUNK],
            out: [0.0; CHUNK],
        }
    }

    /// Takes one captured sample in `-1.0..=1.0`; every 10 ms hands back
    /// the cleaned chunk.
    pub(crate) fn push(&mut self, sample: f32) -> Option<&[f32; CHUNK]> {
        self.capture[self.filled] = sample;
        self.filled += 1;
        if self.filled < CHUNK {
            return None;
        }
        self.filled = 0;
        self.reference.take_chunk(&mut self.render);
        let processed = self
            .apm
            .process_render_f32(&[&self.render], &mut [&mut self.render_out])
            .and_then(|()| {
                self.apm
                    .process_capture_f32(&[&self.capture], &mut [&mut self.out])
            });
        if processed.is_err() {
            self.out = self.capture;
        }
        Some(&self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: usize = 100;

    struct Noise(u32);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0 as f32 / u32::MAX as f32 * 2.0 - 1.0
        }
    }

    fn energy(samples: &[f32]) -> f32 {
        samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32
    }

    fn db(ratio: f32) -> f32 {
        10.0 * ratio.log10()
    }

    fn run(
        chunks: usize,
        processor: &mut CaptureProcessor,
        mut captured: impl FnMut(usize) -> f32,
    ) -> (Vec<f32>, Vec<f32>) {
        let mut input = Vec::new();
        let mut output = Vec::new();
        for n in 0..chunks * CHUNK {
            let sample = captured(n);
            input.push(sample);
            if let Some(chunk) = processor.push(sample) {
                output.extend_from_slice(chunk);
            }
        }
        (input, output)
    }

    #[test]
    fn the_far_end_played_back_into_the_microphone_is_cancelled() {
        const ECHO_DELAY: usize = 4 * CHUNK;
        let reference = EchoReference::default();
        let mut processor = CaptureProcessor::new(reference.clone());
        let mut far = Noise(0x9e37_79b9);
        let mut played = VecDeque::from(vec![0.0f32; ECHO_DELAY]);
        let mut speaker = [0.0f32; CHUNK];
        let (input, output) = run(8 * SECOND, &mut processor, |n| {
            if n % CHUNK == 0 {
                for slot in &mut speaker {
                    *slot = far.next() * 0.3;
                }
                reference.record(&speaker);
                played.extend(speaker);
            }
            played.pop_front().unwrap_or(0.0) * 0.5
        });
        let last = output.len() - 2 * SECOND * CHUNK;
        let reduction = db(energy(&input[last..]) / energy(&output[last..]));
        assert!(reduction > 20.0, "echo only {reduction:.1} dB lower");
    }

    #[test]
    fn steady_background_noise_is_turned_down() {
        let mut processor = CaptureProcessor::new(EchoReference::default());
        let mut hiss = Noise(0x1234_5678);
        let (input, output) = run(4 * SECOND, &mut processor, |_| hiss.next() * 0.02);
        let last = output.len() - SECOND * CHUNK;
        let reduction = db(energy(&input[last..]) / energy(&output[last..]));
        assert!(reduction > 6.0, "noise only {reduction:.1} dB lower");
    }

    #[test]
    fn talking_with_a_silent_far_end_comes_through() {
        let mut processor = CaptureProcessor::new(EchoReference::default());
        let voice = |n: usize| {
            let t = n as f32 / 8_000.0;
            let syllables = (std::f32::consts::TAU * 3.0 * t).sin().max(0.0);
            let pitch = (std::f32::consts::TAU * 220.0 * t).sin()
                + 0.5 * (std::f32::consts::TAU * 660.0 * t).sin();
            0.3 * syllables * pitch
        };
        let (input, output) = run(4 * SECOND, &mut processor, voice);
        let last = output.len() - SECOND * CHUNK;
        let loss = db(energy(&input[last..]) / energy(&output[last..]));
        assert!(loss < 6.0, "voice {loss:.1} dB quieter");
    }

    #[test]
    fn the_reference_never_holds_more_than_its_buffer() {
        let reference = EchoReference::default();
        for _ in 0..100 {
            reference.record(&[0.5; CHUNK]);
        }
        assert_eq!(reference.lock().len(), REFERENCE_BUFFER);
    }

    #[test]
    fn a_short_reference_is_padded_with_silence() {
        let reference = EchoReference::default();
        reference.record(&[0.5; 10]);
        let mut chunk = [1.0; CHUNK];
        reference.take_chunk(&mut chunk);
        assert!(chunk[..10].iter().all(|s| *s == 0.5));
        assert!(chunk[10..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_chunk_comes_out_every_ten_milliseconds() {
        let mut processor = CaptureProcessor::new(EchoReference::default());
        let chunks = (0..8 * CHUNK)
            .filter(|_| processor.push(0.0).is_some())
            .count();
        assert_eq!(chunks, 8);
    }
}
