//! Rate conversion and buffering between audio devices and the call's
//! 8 kHz mono, kept apart from cpal so its tests run without the feature.

use std::collections::VecDeque;

use crate::rtp::SAMPLES_PER_PACKET;

/// What the send loop keeps when it takes a frame. Some devices deliver
/// 40 ms or more per callback, so this leaves room for one such burst.
pub(crate) const MICROPHONE_BUFFER: usize = 4 * SAMPLES_PER_PACKET;
/// A ceiling for when nothing reads the microphone at all.
pub(crate) const CAPTURE_LIMIT: usize = 50 * SAMPLES_PER_PACKET;
/// Room for a little jitter; anything older is cut to keep the delay down.
pub(crate) const SPEAKER_BUFFER: usize = 4 * SAMPLES_PER_PACKET;
const SPEAKER_PREFILL: usize = 2 * SAMPLES_PER_PACKET;

/// The speaker's queue. After running dry it waits for two frames before
/// playing again, so one late packet doesn't turn into a click per frame.
#[derive(Default)]
pub(crate) struct PlayoutBuffer {
    samples: VecDeque<i16>,
    playing: bool,
}

impl PlayoutBuffer {
    pub(crate) fn push(&mut self, frame: &[i16], limit: usize) {
        self.samples.extend(frame);
        trim(&mut self.samples, limit);
        if self.samples.len() >= SPEAKER_PREFILL {
            self.playing = true;
        }
    }

    pub(crate) fn pop(&mut self) -> Option<i16> {
        if !self.playing {
            return None;
        }
        let sample = self.samples.pop_front();
        if sample.is_none() {
            self.playing = false;
        }
        sample
    }
}

/// Averages each output period's input samples. A box filter is cheap but
/// only a rough low-pass: some sibilance above 4 kHz still folds back.
pub(crate) struct Decimator {
    step: f64,
    pos: f64,
    sum: f32,
    count: u32,
}

impl Decimator {
    pub(crate) fn new(from_hz: f64, to_hz: f64) -> Self {
        Self {
            step: (from_hz / to_hz).max(1.0),
            pos: 0.0,
            sum: 0.0,
            count: 0,
        }
    }

    pub(crate) fn push(&mut self, sample: f32) -> Option<f32> {
        self.sum += sample;
        self.count += 1;
        self.pos += 1.0;
        if self.pos < self.step {
            return None;
        }
        self.pos -= self.step;
        let average = self.sum / self.count as f32;
        self.sum = 0.0;
        self.count = 0;
        Some(average)
    }
}

/// Linear interpolation from a lower rate up to the device's.
pub(crate) struct Upsampler {
    step: f64,
    pos: f64,
    previous: f32,
    current: f32,
}

impl Upsampler {
    pub(crate) fn new(from_hz: f64, to_hz: f64) -> Self {
        Self {
            step: (from_hz / to_hz).min(1.0),
            pos: 1.0,
            previous: 0.0,
            current: 0.0,
        }
    }

    pub(crate) fn next(&mut self, mut input: impl FnMut() -> f32) -> f32 {
        while self.pos >= 1.0 {
            self.pos -= 1.0;
            self.previous = self.current;
            self.current = input();
        }
        let value = self.previous + (self.current - self.previous) * self.pos as f32;
        self.pos += self.step;
        value
    }
}

pub(crate) fn take_frame(samples: &mut VecDeque<i16>) -> Option<Vec<i16>> {
    (samples.len() >= SAMPLES_PER_PACKET).then(|| samples.drain(..SAMPLES_PER_PACKET).collect())
}

pub(crate) fn trim(samples: &mut VecDeque<i16>, limit: usize) {
    let excess = samples.len().saturating_sub(limit);
    samples.drain(..excess);
}

pub(crate) fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::SAMPLE_RATE_HZ;

    #[test]
    fn a_48_khz_microphone_comes_out_at_8_khz_with_its_level_kept() {
        let mut decimator = Decimator::new(48_000.0, SAMPLE_RATE_HZ);
        let out: Vec<f32> = (0..4800).filter_map(|_| decimator.push(0.5)).collect();
        assert_eq!(out.len(), 800);
        assert!(out.iter().all(|s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn a_44_1_khz_microphone_keeps_its_duration() {
        let mut decimator = Decimator::new(44_100.0, SAMPLE_RATE_HZ);
        let out = (0..44_100)
            .filter(|_| decimator.push(0.0).is_some())
            .count();
        assert!((7_999..=8_001).contains(&out), "{out}");
    }

    #[test]
    fn the_box_filter_cancels_a_tone_above_what_8_khz_can_carry() {
        let mut decimator = Decimator::new(48_000.0, SAMPLE_RATE_HZ);
        let tone = |n: usize| (std::f32::consts::TAU * 8_000.0 * n as f32 / 48_000.0).sin();
        let out: Vec<f32> = (0..4800).filter_map(|n| decimator.push(tone(n))).collect();
        assert!(out.iter().all(|s| s.abs() < 1e-3));
    }

    #[test]
    fn upsampling_to_48_khz_interpolates_between_call_samples() {
        let mut upsampler = Upsampler::new(SAMPLE_RATE_HZ, 48_000.0);
        let mut input = [0.0f32, 0.6, 0.6].into_iter();
        let out: Vec<f32> = (0..13)
            .map(|_| upsampler.next(|| input.next().unwrap_or(0.6)))
            .collect();
        assert!(out[6..12].windows(2).all(|w| w[0] < w[1]), "{out:?}");
        assert!((out[12] - 0.6).abs() < 1e-6, "{out:?}");
        let calls = {
            let mut upsampler = Upsampler::new(SAMPLE_RATE_HZ, 48_000.0);
            let mut pulled = 0;
            for _ in 0..48_000 {
                upsampler.next(|| {
                    pulled += 1;
                    0.0
                });
            }
            pulled
        };
        assert!((7_999..=8_001).contains(&calls), "{calls}");
    }

    #[test]
    fn frames_go_out_only_once_a_whole_one_is_buffered() {
        let mut samples: VecDeque<i16> = (0..SAMPLES_PER_PACKET as i16 - 1).collect();
        assert!(take_frame(&mut samples).is_none());
        samples.push_back(1);
        assert_eq!(
            take_frame(&mut samples).map(|f| f.len()),
            Some(SAMPLES_PER_PACKET)
        );
        assert!(samples.is_empty());
    }

    #[test]
    fn a_backlog_is_cut_to_the_newest_samples() {
        let mut samples: VecDeque<i16> = (0..3000).map(|n| n as i16).collect();
        trim(&mut samples, SPEAKER_BUFFER);
        assert_eq!(samples.len(), SPEAKER_BUFFER);
        assert_eq!(samples.back(), Some(&2999));
    }

    #[test]
    fn the_speaker_waits_for_two_frames_after_running_dry() {
        let frame = vec![1i16; SAMPLES_PER_PACKET];
        let mut buffer = PlayoutBuffer::default();
        buffer.push(&frame, SPEAKER_BUFFER);
        assert_eq!(buffer.pop(), None);
        buffer.push(&frame, SPEAKER_BUFFER);
        let played = std::iter::from_fn(|| buffer.pop()).count();
        assert_eq!(played, 2 * SAMPLES_PER_PACKET);
        buffer.push(&frame, SPEAKER_BUFFER);
        assert_eq!(buffer.pop(), None);
    }

    #[test]
    fn late_packets_cannot_pile_up_delay_past_the_limit() {
        let frame = vec![1i16; SAMPLES_PER_PACKET];
        let mut buffer = PlayoutBuffer::default();
        for _ in 0..50 {
            buffer.push(&frame, SPEAKER_BUFFER);
        }
        assert_eq!(std::iter::from_fn(|| buffer.pop()).count(), SPEAKER_BUFFER);
    }

    #[test]
    fn full_scale_samples_clip_instead_of_wrapping() {
        assert_eq!(to_i16(2.0), i16::MAX);
        assert_eq!(to_i16(-2.0), -i16::MAX);
    }
}
