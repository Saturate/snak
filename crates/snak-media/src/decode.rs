//! Decodes the far end's H.264 into BGRA pictures on a thread of its own,
//! keeping only the newest so a slow viewer skips frames instead of lagging.

use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use crate::VideoSink;
use snak_rtp::video::AccessUnit;

const QUEUED_UNITS: usize = 4;
/// 1080p. The far end picks the size, so anything larger is dropped.
const MAX_PIXELS: usize = 1920 * 1080;

#[derive(Clone)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub bgra: Arc<[u8]>,
    /// Grows with every decoded picture.
    pub sequence: u64,
}

/// The newest decoded picture, shared between the decoder and the viewer.
#[derive(Clone, Default)]
pub struct LatestPicture(Arc<Mutex<Option<Picture>>>);

impl LatestPicture {
    pub fn get(&self) -> Option<Picture> {
        lock(&self.0).clone()
    }

    pub(crate) fn set(&self, picture: Picture) {
        *lock(&self.0) = Some(picture);
    }

    pub fn clear(&self) {
        *lock(&self.0) = None;
    }
}

/// A [`VideoSink`] that hands access units to the decoder thread. Units are
/// dropped when the decoder falls behind; the thread ends with the sink.
pub struct DecodingSink {
    units: SyncSender<AccessUnit>,
}

impl DecodingSink {
    pub fn start(latest: LatestPicture) -> anyhow::Result<Self> {
        let (units, queue) = mpsc::sync_channel::<AccessUnit>(QUEUED_UNITS);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<anyhow::Result<()>>(1);
        thread::Builder::new()
            .name("snak-video-decode".into())
            .spawn(move || {
                let mut decoder = match Decoder::new() {
                    Ok(decoder) => {
                        let _ = ready_tx.send(Ok(()));
                        decoder
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!("decoder: {e}")));
                        return;
                    }
                };
                let mut sequence = 0;
                while let Ok(unit) = queue.recv() {
                    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        match decoder.decode(&unit.to_annex_b()) {
                            Ok(Some(yuv)) => to_picture(&yuv, sequence + 1),
                            _ => None,
                        }
                    }));
                    if let Ok(Some(picture)) = decoded {
                        sequence = picture.sequence;
                        latest.set(picture);
                    }
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("decoder thread ended"))??;
        Ok(Self { units })
    }
}

impl VideoSink for DecodingSink {
    fn show(&mut self, unit: AccessUnit) {
        let _ = self.units.try_send(unit);
    }
}

fn to_picture(yuv: &openh264::decoder::DecodedYUV<'_>, sequence: u64) -> Option<Picture> {
    let (width, height) = yuv.dimensions();
    if !acceptable_size(width, height) {
        return None;
    }
    let mut pixels = vec![0u8; width * height * 4];
    yuv.write_rgba8(&mut pixels);
    rgba_to_bgra(&mut pixels);
    Some(Picture {
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        bgra: pixels.into(),
        sequence,
    })
}

fn acceptable_size(width: usize, height: usize) -> bool {
    width > 0
        && height > 0
        && width.is_multiple_of(2)
        && height.is_multiple_of(2)
        && width.saturating_mul(height) <= MAX_PIXELS
}

fn rgba_to_bgra(pixels: &mut [u8]) {
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use openh264::encoder::Encoder;
    use openh264::formats::YUVBuffer;

    use super::*;
    use snak_rtp::video::split_annex_b;

    #[test]
    fn pictures_the_converter_cannot_handle_safely_are_dropped() {
        assert!(acceptable_size(1920, 1080));
        assert!(acceptable_size(64, 48));
        assert!(!acceptable_size(64, 47));
        assert!(!acceptable_size(63, 48));
        assert!(!acceptable_size(0, 48));
        assert!(!acceptable_size(4096, 2304));
    }

    #[test]
    fn red_and_blue_trade_places() {
        let mut pixels = [1, 2, 3, 4, 5, 6, 7, 8];
        rgba_to_bgra(&mut pixels);
        assert_eq!(pixels, [3, 2, 1, 4, 7, 6, 5, 8]);
    }

    #[test]
    fn an_encoded_frame_comes_out_as_a_picture_of_the_same_size() {
        let (width, height) = (64, 48);
        let mut encoder = Encoder::new().expect("encoder");
        let frame = YUVBuffer::new(width, height);
        let stream = encoder.encode(&frame).expect("encode").to_vec();
        let unit = AccessUnit {
            timestamp: 0,
            nals: split_annex_b(&stream)
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect(),
        };
        let latest = LatestPicture::default();
        let mut sink = DecodingSink::start(latest.clone()).expect("decoder");
        sink.show(unit);
        let started = Instant::now();
        let picture = loop {
            if let Some(picture) = latest.get() {
                break picture;
            }
            assert!(started.elapsed() < Duration::from_secs(5), "no picture");
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!((picture.width, picture.height), (64, 48));
        assert_eq!(picture.bgra.len(), 64 * 48 * 4);
        assert_eq!(picture.sequence, 1);
    }
}
