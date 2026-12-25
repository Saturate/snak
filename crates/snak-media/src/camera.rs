//! The local camera as a [`VideoSource`]. One thread takes pictures from a
//! [`FrameGrabber`] and keeps only the newest; a second encodes whatever is
//! newest when it is free, so a slow encoder skips pictures instead of
//! falling behind. Encoded frames wait in a short queue for the send loop.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use snak_rtp::video::VideoClock;

use crate::decode::LatestPicture;
use crate::encode::{EncoderSettings, H264Encoder, I420, RawFrame};
use crate::{VideoFrame, VideoSource};

/// Encoded frames the send loop hasn't taken yet. It polls every 10 ms,
/// so this only fills when the runtime stalls; then the queue is dropped
/// and the next frame is a keyframe.
const QUEUED_FRAMES: usize = 4;
/// Grab errors in a row before the camera counts as gone.
const MAX_GRAB_ERRORS: u32 = 30;
const GRAB_RETRY: Duration = Duration::from_millis(100);
/// Width of the self-view copy.
const PREVIEW_WIDTH: usize = 320;

/// Delivers raw pictures, blocking until the next one. Lives on the
/// capture thread, so it needn't be `Send`.
pub trait FrameGrabber: 'static {
    fn grab(&mut self) -> anyhow::Result<RawFrame>;
}

/// What a camera did, for the call's log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CameraStats {
    pub captured: u64,
    /// Pictures the encoder never saw because a newer one replaced them.
    pub replaced: u64,
    pub encoded: u64,
    /// Pictures whose size or bytes didn't add up, or that the encoder
    /// skipped for the bitrate.
    pub unusable: u64,
    pub grab_errors: u64,
}

#[derive(Default)]
struct Counters {
    captured: AtomicU64,
    replaced: AtomicU64,
    encoded: AtomicU64,
    unusable: AtomicU64,
    grab_errors: AtomicU64,
}

struct Captured {
    frame: RawFrame,
    timestamp: u32,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    keyframe: AtomicBool,
    newest: Mutex<Option<Captured>>,
    wake: Condvar,
    encoded: Mutex<VecDeque<VideoFrame>>,
    counters: Counters,
}

impl Shared {
    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.notify_all();
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// A running camera. Dropping it stops both threads; the camera itself
/// closes once its current grab returns.
pub struct CameraSource {
    shared: Arc<Shared>,
}

impl CameraSource {
    /// Starts capturing from whatever `open` returns, on its own thread,
    /// and returns once it is open. Each encoded picture is also copied,
    /// smaller, into `preview` when there is one.
    pub fn start<G, F>(
        open: F,
        settings: EncoderSettings,
        preview: Option<LatestPicture>,
    ) -> anyhow::Result<Self>
    where
        G: FrameGrabber,
        F: FnOnce() -> anyhow::Result<G> + Send + 'static,
    {
        let clock = VideoClock::new()?;
        let source = Self {
            shared: Arc::default(),
        };
        let (ready_tx, ready_rx) = mpsc::sync_channel::<anyhow::Result<()>>(1);
        let shared = source.shared.clone();
        thread::Builder::new()
            .name("snak-video-encode".into())
            .spawn(move || match H264Encoder::new(settings) {
                Ok(encoder) => {
                    let _ = ready_tx.send(Ok(()));
                    encode_loop(&shared, encoder, preview.as_ref());
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("encoder thread ended"))??;

        let (ready_tx, ready_rx) = mpsc::sync_channel::<anyhow::Result<()>>(1);
        let shared = source.shared.clone();
        thread::Builder::new()
            .name("snak-camera".into())
            .spawn(move || match open() {
                Ok(grabber) => {
                    let _ = ready_tx.send(Ok(()));
                    capture_loop(&shared, grabber, &clock);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("camera thread ended"))??;
        Ok(source)
    }

    /// The default camera, set up for a call.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn open_default(preview: Option<LatestPicture>) -> anyhow::Result<Self> {
        Self::start(webcam::Webcam::open_default, EncoderSettings::CALL, preview)
    }

    /// The camera stopped delivering pictures and won't come back.
    pub fn failed(&self) -> bool {
        self.shared.stopped()
    }

    pub fn stats(&self) -> CameraStats {
        let c = &self.shared.counters;
        CameraStats {
            captured: c.captured.load(Ordering::Relaxed),
            replaced: c.replaced.load(Ordering::Relaxed),
            encoded: c.encoded.load(Ordering::Relaxed),
            unusable: c.unusable.load(Ordering::Relaxed),
            grab_errors: c.grab_errors.load(Ordering::Relaxed),
        }
    }
}

impl Drop for CameraSource {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

impl VideoSource for CameraSource {
    fn next_access_unit(&mut self) -> Option<VideoFrame> {
        lock(&self.shared.encoded).pop_front()
    }

    fn request_keyframe(&mut self) {
        self.shared.keyframe.store(true, Ordering::Relaxed);
    }
}

fn capture_loop<G: FrameGrabber>(shared: &Shared, mut grabber: G, clock: &VideoClock) {
    let mut errors_in_a_row = 0;
    while !shared.stopped() {
        match grabber.grab() {
            Ok(frame) => {
                errors_in_a_row = 0;
                let timestamp = clock.now();
                shared.counters.captured.fetch_add(1, Ordering::Relaxed);
                let replaced = lock(&shared.newest).replace(Captured { frame, timestamp });
                if replaced.is_some() {
                    shared.counters.replaced.fetch_add(1, Ordering::Relaxed);
                }
                shared.wake.notify_one();
            }
            Err(_) => {
                shared.counters.grab_errors.fetch_add(1, Ordering::Relaxed);
                errors_in_a_row += 1;
                if errors_in_a_row >= MAX_GRAB_ERRORS {
                    shared.stop();
                    return;
                }
                thread::sleep(GRAB_RETRY);
            }
        }
    }
}

fn encode_loop(shared: &Shared, mut encoder: H264Encoder, preview: Option<&LatestPicture>) {
    let settings = encoder.settings();
    let mut sequence = 0;
    loop {
        let captured = {
            let mut newest = lock(&shared.newest);
            loop {
                if shared.stopped() {
                    return;
                }
                if let Some(captured) = newest.take() {
                    break captured;
                }
                newest = shared.wake.wait(newest).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(picture) = I420::from_frame(&captured.frame, settings.width, settings.height)
        else {
            shared.counters.unusable.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if shared.keyframe.swap(false, Ordering::Relaxed) {
            encoder.request_keyframe();
        }
        let annex_b = match encoder.encode_i420(&picture) {
            Ok(Some(annex_b)) => annex_b,
            Ok(None) | Err(_) => {
                shared.counters.unusable.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        shared.counters.encoded.fetch_add(1, Ordering::Relaxed);
        {
            let mut queue = lock(&shared.encoded);
            if queue.len() >= QUEUED_FRAMES {
                queue.clear();
                shared.keyframe.store(true, Ordering::Relaxed);
            }
            queue.push_back(VideoFrame {
                annex_b,
                timestamp: captured.timestamp,
            });
        }
        if let Some(preview) = preview {
            sequence += 1;
            if let Some(small) = picture.to_preview(PREVIEW_WIDTH, sequence) {
                preview.set(small);
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes per row of a packed picture: the platform may pad rows to an
/// alignment, which shows as a buffer longer than `row * height`.
fn packed_stride(row: usize, height: usize, len: usize) -> usize {
    if height == 0 {
        return row;
    }
    [
        row,
        row.next_multiple_of(16),
        row.next_multiple_of(32),
        row.next_multiple_of(64),
    ]
    .into_iter()
    .find(|stride| stride * height == len)
    .unwrap_or(row)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod webcam {
    use std::sync::mpsc;
    use std::time::Duration;

    use nokhwa::Camera;
    use nokhwa::utils::{
        CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution,
    };

    use super::{FrameGrabber, packed_stride};
    use crate::encode::{PixelFormat, RawFrame};

    /// How long to wait for the user to answer the system's camera prompt.
    const PERMISSION_WAIT: Duration = Duration::from_secs(60);
    const WANTED_FPS: u32 = 30;
    /// Formats Snak converts itself. MJPEG would need a JPEG decoder.
    pub(super) const READABLE: [FrameFormat; 5] = [
        FrameFormat::YUYV,
        FrameFormat::NV12,
        FrameFormat::RAWRGB,
        FrameFormat::RAWBGR,
        FrameFormat::GRAY,
    ];
    /// Sizes to ask for, best first: at or just above the 640x360 we send,
    /// where webcams still give 30 fps uncompressed.
    const SIZES: [(u32, u32); 7] = [
        (640, 360),
        (640, 480),
        (848, 480),
        (960, 540),
        (800, 600),
        (1280, 720),
        (320, 240),
    ];

    /// The requests to try in order. nokhwa's `Closest` only works when the
    /// exact size exists, so each size is its own request; the last takes
    /// any readable format.
    pub(super) fn requests() -> Vec<RequestedFormatType> {
        let mut requests = Vec::new();
        for format in [FrameFormat::YUYV, FrameFormat::NV12] {
            for (width, height) in SIZES {
                requests.push(RequestedFormatType::Closest(CameraFormat::new(
                    Resolution::new(width, height),
                    format,
                    WANTED_FPS,
                )));
            }
        }
        requests.push(RequestedFormatType::None);
        requests
    }

    pub(super) struct Webcam {
        camera: Camera,
        format: PixelFormat,
    }

    impl Webcam {
        pub(super) fn open_default() -> anyhow::Result<Self> {
            ensure_permission()?;
            let index = CameraIndex::Index(0);
            for request in requests() {
                let request = RequestedFormat::with_formats(request, &READABLE);
                let Ok(mut camera) = Camera::new(index.clone(), request) else {
                    continue;
                };
                let format = pixel_format(camera.frame_format())
                    .ok_or_else(|| anyhow::anyhow!("camera picked a format Snak can't read"))?;
                camera
                    .open_stream()
                    .map_err(|_| anyhow::anyhow!("the camera wouldn't start"))?;
                return Ok(Self { camera, format });
            }
            anyhow::bail!("no camera Snak can use: none found, busy, or only sending MJPEG")
        }
    }

    impl FrameGrabber for Webcam {
        fn grab(&mut self) -> anyhow::Result<RawFrame> {
            let buffer = self
                .camera
                .frame()
                .map_err(|_| anyhow::anyhow!("no picture from the camera"))?;
            let resolution = buffer.resolution();
            let width = usize::try_from(resolution.width())?;
            let height = usize::try_from(resolution.height())?;
            let data = buffer.buffer().to_vec();
            let stride = match self.format {
                PixelFormat::Yuyv => packed_stride(width.div_ceil(2) * 4, height, data.len()),
                PixelFormat::Rgb | PixelFormat::Bgr => packed_stride(width * 3, height, data.len()),
                _ => width,
            };
            Ok(RawFrame {
                width,
                height,
                stride,
                format: self.format,
                data,
            })
        }
    }

    fn pixel_format(format: FrameFormat) -> Option<PixelFormat> {
        match format {
            FrameFormat::YUYV => Some(PixelFormat::Yuyv),
            FrameFormat::NV12 => Some(PixelFormat::Nv12),
            FrameFormat::RAWRGB => Some(PixelFormat::Rgb),
            FrameFormat::RAWBGR => Some(PixelFormat::Bgr),
            FrameFormat::GRAY => Some(PixelFormat::Gray),
            FrameFormat::MJPEG => None,
        }
    }

    /// macOS asks the user once; elsewhere this passes straight through.
    fn ensure_permission() -> anyhow::Result<()> {
        if nokhwa::nokhwa_check() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        nokhwa::nokhwa_initialize(move |granted| {
            let _ = tx.send(granted);
        });
        match rx.recv_timeout(PERMISSION_WAIT) {
            Ok(true) => Ok(()),
            Ok(false) => anyhow::bail!(
                "camera access is off for Snak; allow it in System Settings, Privacy & Security, Camera"
            ),
            Err(_) => anyhow::bail!("no answer to the camera permission prompt"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::encode::PixelFormat;
    use snak_rtp::video::{NalKind, split_annex_b};

    const SMALL: EncoderSettings = EncoderSettings {
        width: 64,
        height: 36,
        frame_rate: 30,
        bitrate_bps: 200_000,
        keyframe_interval: 0,
    };

    /// A camera that draws a moving bar, about 100 pictures a second.
    struct Synthetic {
        step: usize,
        dropped: Arc<AtomicBool>,
    }

    impl FrameGrabber for Synthetic {
        fn grab(&mut self) -> anyhow::Result<RawFrame> {
            thread::sleep(Duration::from_millis(10));
            self.step += 1;
            let (width, height) = (128, 72);
            let mut data = vec![16u8; width * height];
            for y in 0..height {
                for x in 0..width {
                    if (x + self.step * 4) % width < 20 {
                        data[y * width + x] = 235;
                    }
                }
            }
            Ok(RawFrame::tight(width, height, PixelFormat::Gray, data))
        }
    }

    impl Drop for Synthetic {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }

    struct Broken;

    impl FrameGrabber for Broken {
        fn grab(&mut self) -> anyhow::Result<RawFrame> {
            anyhow::bail!("unplugged")
        }
    }

    fn synthetic(preview: Option<LatestPicture>) -> (CameraSource, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        let source = CameraSource::start(
            move || {
                Ok(Synthetic {
                    step: 0,
                    dropped: flag,
                })
            },
            SMALL,
            preview,
        )
        .expect("camera");
        (source, dropped)
    }

    fn wait_for<T>(mut poll: impl FnMut() -> Option<T>) -> T {
        let started = Instant::now();
        loop {
            if let Some(value) = poll() {
                return value;
            }
            assert!(started.elapsed() < Duration::from_secs(5), "timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn is_keyframe(frame: &VideoFrame) -> bool {
        split_annex_b(&frame.annex_b)
            .iter()
            .any(|n| n.first().is_some_and(|&h| NalKind::of(h) == NalKind::Idr))
    }

    #[test]
    fn frames_start_with_a_keyframe_and_their_timestamps_move_forward() {
        let (mut source, _) = synthetic(None);
        let first = wait_for(|| source.next_access_unit());
        assert!(is_keyframe(&first));
        let second = wait_for(|| source.next_access_unit());
        let ahead = second.timestamp.wrapping_sub(first.timestamp);
        assert!(ahead > 0 && ahead < 90_000, "{ahead}");
    }

    #[test]
    fn a_keyframe_request_brings_one() {
        let (mut source, _) = synthetic(None);
        for _ in 0..5 {
            wait_for(|| source.next_access_unit());
        }
        source.request_keyframe();
        let keyframe = wait_for(|| source.next_access_unit().filter(is_keyframe));
        assert!(!keyframe.annex_b.is_empty());
    }

    #[test]
    fn an_unread_queue_stays_short() {
        let (source, _) = synthetic(None);
        wait_for(|| (source.stats().encoded > 3 * QUEUED_FRAMES as u64).then_some(()));
        assert!(lock(&source.shared.encoded).len() <= QUEUED_FRAMES);
    }

    #[test]
    fn the_self_view_gets_a_small_picture() {
        let preview = LatestPicture::default();
        let (_source, _) = synthetic(Some(preview.clone()));
        let picture = wait_for(|| preview.get());
        assert_eq!((picture.width, picture.height), (64, 36));
        assert_eq!(picture.bgra.len(), 64 * 36 * 4);
    }

    #[test]
    fn dropping_the_source_closes_the_camera() {
        let (source, dropped) = synthetic(None);
        drop(source);
        wait_for(|| dropped.load(Ordering::Relaxed).then_some(()));
    }

    #[test]
    fn a_camera_that_wont_open_is_an_error() {
        let result = CameraSource::start(
            || -> anyhow::Result<Synthetic> { anyhow::bail!("busy") },
            SMALL,
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn a_camera_that_keeps_failing_counts_as_gone() {
        let source = CameraSource::start(|| Ok(Broken), SMALL, None).expect("opens");
        let started = Instant::now();
        while !source.failed() {
            assert!(started.elapsed() < Duration::from_secs(10), "never gave up");
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(source.stats().grab_errors, u64::from(MAX_GRAB_ERRORS));
    }

    #[test]
    fn padded_rows_are_recognised() {
        assert_eq!(packed_stride(1280, 360, 1280 * 360), 1280);
        assert_eq!(packed_stride(1270, 10, 1280 * 10), 1280);
        assert_eq!(packed_stride(1250, 10, 1280 * 10), 1280);
        assert_eq!(packed_stride(1270, 10, 1270 * 10 + 7), 1270);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    mod formats {
        use nokhwa::utils::{CameraFormat, FrameFormat, RequestedFormat};

        use super::super::webcam::{READABLE, requests};

        fn pick(available: &[CameraFormat]) -> Option<CameraFormat> {
            requests().into_iter().find_map(|request| {
                RequestedFormat::with_formats(request, &READABLE).fulfill(available)
            })
        }

        fn format(width: u32, height: u32, fourcc: FrameFormat, fps: u32) -> CameraFormat {
            CameraFormat::new_from(width, height, fourcc, fps)
        }

        #[test]
        fn a_typical_webcam_gives_uncompressed_vga_at_thirty() {
            let available = [
                format(1920, 1080, FrameFormat::MJPEG, 30),
                format(1280, 720, FrameFormat::MJPEG, 30),
                format(1280, 720, FrameFormat::YUYV, 10),
                format(640, 480, FrameFormat::YUYV, 30),
                format(640, 480, FrameFormat::YUYV, 15),
            ];
            assert_eq!(
                pick(&available),
                Some(format(640, 480, FrameFormat::YUYV, 30))
            );
        }

        #[test]
        fn an_exact_match_wins() {
            let available = [
                format(640, 480, FrameFormat::YUYV, 30),
                format(640, 360, FrameFormat::YUYV, 30),
            ];
            assert_eq!(
                pick(&available),
                Some(format(640, 360, FrameFormat::YUYV, 30))
            );
        }

        #[test]
        fn an_odd_size_still_opens_in_a_readable_format() {
            let available = [
                format(1024, 576, FrameFormat::MJPEG, 30),
                format(1024, 576, FrameFormat::RAWRGB, 30),
            ];
            assert_eq!(
                pick(&available),
                Some(format(1024, 576, FrameFormat::RAWRGB, 30))
            );
        }

        #[test]
        fn a_camera_that_only_sends_jpeg_is_refused() {
            assert_eq!(pick(&[format(1280, 720, FrameFormat::MJPEG, 30)]), None);
        }
    }
}
