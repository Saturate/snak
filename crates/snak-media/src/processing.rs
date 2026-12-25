//! Echo cancellation and noise suppression for the microphone, through
//! sonora (a Rust port of WebRTC's audio processing). Runs on the call's
//! 8 kHz samples in 10 ms chunks; sonora works internally at 16 kHz.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use sonora::config::{EchoCanceller, NoiseSuppression};
use sonora::{AudioProcessing, Config, StreamConfig};

/// Samples in one 10 ms chunk at 8 kHz, the unit sonora processes.
pub(crate) const CHUNK: usize = 80;
/// A ceiling on what the speaker played that waits for the microphone,
/// for when the microphone stalls. Normally the microphone takes every
/// whole chunk each 10 ms and sonora's own render buffer absorbs the
/// two devices' bursts, so the queue stays far below this.
pub(crate) const REFERENCE_LIMIT: usize = 20 * CHUNK;

const STREAM: StreamConfig = StreamConfig::new(8_000, 1);

/// What the speaker actually played, for the microphone's echo canceller.
/// Clones share one buffer; give the same one to the speaker and the
/// microphone of a call.
#[derive(Clone)]
pub struct EchoReference {
    samples: Arc<Mutex<VecDeque<f32>>>,
}

impl Default for EchoReference {
    fn default() -> Self {
        Self {
            samples: Arc::new(Mutex::new(VecDeque::with_capacity(REFERENCE_LIMIT))),
        }
    }
}

impl EchoReference {
    /// Adds what was just played, dropping the oldest samples past the
    /// limit first so the queue never grows past its first allocation.
    pub(crate) fn record(&self, played: &[f32]) {
        let played = &played[played.len().saturating_sub(REFERENCE_LIMIT)..];
        let mut samples = self.lock();
        let excess = (samples.len() + played.len()).saturating_sub(REFERENCE_LIMIT);
        samples.drain(..excess);
        samples.extend(played);
    }

    /// Forgets what was played, for when another speaker takes over and
    /// the old one's sound shouldn't be cancelled any more.
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// Moves every whole chunk into `out` and leaves the partial rest;
    /// returns how many samples were moved.
    pub(crate) fn take_whole_chunks(&self, out: &mut [f32; REFERENCE_LIMIT]) -> usize {
        let mut samples = self.lock();
        let whole = samples.len() / CHUNK * CHUNK;
        for (slot, sample) in out.iter_mut().zip(samples.drain(..whole)) {
            *slot = sample;
        }
        whole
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
    render: Box<[f32; REFERENCE_LIMIT]>,
    render_out: [f32; CHUNK],
    out: [f32; CHUNK],
}

impl CaptureProcessor {
    /// Starts with an empty reference: whatever the speaker played before
    /// this microphone opened can't line up with what it captures.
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
        reference.clear();
        Self {
            apm,
            reference,
            capture: [0.0; CHUNK],
            filled: 0,
            render: Box::new([0.0; REFERENCE_LIMIT]),
            render_out: [0.0; CHUNK],
            out: [0.0; CHUNK],
        }
    }

    /// Takes one captured sample in `-1.0..=1.0`; every 10 ms hands back
    /// the cleaned chunk. Before each, every whole chunk the speaker played
    /// since goes to the echo canceller; none is invented when it played
    /// nothing.
    pub(crate) fn push(&mut self, sample: f32) -> Option<&[f32; CHUNK]> {
        self.capture[self.filled] = sample;
        self.filled += 1;
        if self.filled < CHUNK {
            return None;
        }
        self.filled = 0;
        let played = self.reference.take_whole_chunks(&mut self.render);
        let mut processed = Ok(());
        for chunk in self.render[..played].chunks_exact(CHUNK) {
            processed = processed.and_then(|()| {
                self.apm
                    .process_render_f32(&[chunk], &mut [&mut self.render_out])
            });
        }
        let processed = processed.and_then(|()| {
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

    const ECHO_10_MS: usize = CHUNK;
    const ECHO_20_MS: usize = 2 * CHUNK;

    /// Plays noise through a speaker whose callback asks for
    /// `speaker_frames` at 48 kHz, and captures its echo `echo_delay`
    /// samples after it plays through a microphone whose callback delivers
    /// `mic_frames`. Returns how much quieter the echo is over the last two
    /// seconds, in dB.
    fn cancel_through_bursts(
        reference: &EchoReference,
        speaker_frames: usize,
        mic_frames: usize,
        echo_delay: usize,
    ) -> f32 {
        const SECONDS: usize = 8;
        const RATE: usize = 8_000;
        let mut processor = CaptureProcessor::new(reference.clone());
        let mut noise = Noise(0x0bad_cafe);
        let far: Vec<f32> = (0..(SECONDS + 1) * RATE)
            .map(|_| noise.next() * 0.3)
            .collect();
        let speaker_step = speaker_frames as f64 / 6.0;
        let mic_step = mic_frames as f64 / 6.0;
        let (mut next_speaker, mut recorded) = (0.0f64, 0usize);
        let (mut next_mic, mut captured) = (mic_step, 0usize);
        let (mut input, mut output) = (Vec::new(), Vec::new());
        for now in 0..SECONDS * RATE {
            if now as f64 >= next_speaker {
                next_speaker += speaker_step;
                let upto = (next_speaker.ceil() as usize).min(far.len());
                reference.record(&far[recorded..upto]);
                recorded = upto;
            }
            if now as f64 >= next_mic {
                next_mic += mic_step;
                for n in captured..now {
                    let echo = n.checked_sub(echo_delay).map_or(0.0, |m| far[m] * 0.5);
                    input.push(echo);
                    if let Some(chunk) = processor.push(echo) {
                        output.extend_from_slice(chunk);
                    }
                }
                captured = now;
            }
        }
        let end = output.len();
        let last = end - 2 * RATE;
        db(energy(&input[last..end]) / energy(&output[last..end]))
    }

    #[test]
    fn audio_played_before_the_microphone_opened_does_not_misalign_the_echo() {
        let reference = EchoReference::default();
        let mut stale = Noise(0x5eed_5eed);
        let before: Vec<f32> = (0..REFERENCE_LIMIT).map(|_| stale.next()).collect();
        reference.record(&before);
        let reduction = cancel_through_bursts(&reference, 480, 480, ECHO_10_MS);
        assert!(reduction > 20.0, "echo only {reduction:.1} dB lower");
    }

    #[test]
    fn devices_with_different_burst_sizes_still_cancel_the_echo() {
        for (speaker, mic) in [(512, 1024), (1024, 512), (1024, 1024), (512, 480)] {
            let reference = EchoReference::default();
            let reduction = cancel_through_bursts(&reference, speaker, mic, ECHO_20_MS);
            assert!(
                reduction > 20.0,
                "speaker {speaker}, microphone {mic}: echo only {reduction:.1} dB lower"
            );
        }
    }

    #[test]
    fn a_stalled_microphone_cannot_grow_the_reference() {
        let reference = EchoReference::default();
        let capacity = reference.lock().capacity();
        for _ in 0..100 {
            reference.record(&[0.5; 3 * CHUNK]);
        }
        reference.record(&[0.25; 2 * REFERENCE_LIMIT]);
        let samples = reference.lock();
        assert_eq!(samples.len(), REFERENCE_LIMIT);
        assert_eq!(samples.capacity(), capacity);
        assert!(samples.iter().all(|s| *s == 0.25));
    }

    #[test]
    fn only_whole_chunks_go_to_the_echo_canceller() {
        let reference = EchoReference::default();
        reference.record(&[0.5; CHUNK + 10]);
        let mut out = Box::new([0.0; REFERENCE_LIMIT]);
        assert_eq!(reference.take_whole_chunks(&mut out), CHUNK);
        assert_eq!(reference.take_whole_chunks(&mut out), 0);
        reference.record(&[0.5; CHUNK - 10]);
        assert_eq!(reference.take_whole_chunks(&mut out), CHUNK);
    }

    #[test]
    fn a_new_microphone_starts_from_an_empty_reference() {
        let reference = EchoReference::default();
        reference.record(&[0.5; 4 * CHUNK]);
        let _processor = CaptureProcessor::new(reference.clone());
        assert!(reference.lock().is_empty());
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
