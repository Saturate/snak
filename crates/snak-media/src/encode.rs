//! Turns raw camera pictures into H.264 access units with OpenH264. Every
//! picture is cropped to the encoder's aspect ratio and scaled to its exact
//! size, so the stream never changes resolution mid-call and the layout an
//! X-H264UC peer is told about stays true.

use std::time::Duration;

use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile,
    RateControlMode, UsageType,
};
use openh264::formats::YUVBuffer;
use openh264::{OpenH264API, Timestamp};

use crate::decode::Picture;

/// How the bytes of a [`RawFrame`] are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Packed 4:2:2, `Y0 U Y1 V`.
    Yuyv,
    /// A Y plane, then interleaved `U V` at half height.
    Nv12,
    /// Y, U and V planes, chroma at half width and height.
    I420,
    Rgb,
    Bgr,
    Rgba,
    Bgra,
    /// Luma only.
    Gray,
}

impl PixelFormat {
    /// The fewest bytes a row can take. NV12's chroma rows hold a `U V`
    /// pair for every two pixels, so an odd width rounds up.
    pub fn min_stride(self, width: usize) -> usize {
        match self {
            Self::Yuyv => width.div_ceil(2) * 4,
            Self::Nv12 => width.div_ceil(2) * 2,
            Self::I420 | Self::Gray => width,
            Self::Rgb | Self::Bgr => width * 3,
            Self::Rgba | Self::Bgra => width * 4,
        }
    }

    /// Rows of `stride` bytes a picture `height` tall fills.
    pub fn rows(self, height: usize) -> usize {
        match self {
            Self::Nv12 | Self::I420 => height + height.div_ceil(2),
            _ => height,
        }
    }

    fn min_len(self, stride: usize, height: usize) -> usize {
        let chroma_rows = height.div_ceil(2);
        match self {
            Self::Nv12 => stride * height + stride * chroma_rows,
            Self::I420 => stride * height + 2 * stride.div_ceil(2) * chroma_rows,
            _ => stride * height,
        }
    }
}

/// One uncompressed picture as a camera delivers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    pub width: usize,
    pub height: usize,
    /// Bytes per row of the first plane. Chroma planes follow at the same
    /// stride (NV12) or half of it (I420).
    pub stride: usize,
    pub format: PixelFormat,
    pub data: Vec<u8>,
}

impl RawFrame {
    /// A frame whose rows have no padding.
    pub fn tight(width: usize, height: usize, format: PixelFormat, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            stride: format.min_stride(width),
            format,
            data,
        }
    }

    fn is_consistent(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.stride >= self.format.min_stride(self.width)
            && self.data.len() >= self.format.min_len(self.stride, self.height)
    }

    fn yuv_at(&self, x: usize, y: usize) -> (u8, u8, u8) {
        let d = &self.data;
        let s = self.stride;
        match self.format {
            PixelFormat::Yuyv => {
                let row = y * s;
                let pair = row + (x / 2) * 4;
                (d[row + x * 2], d[pair + 1], d[pair + 3])
            }
            PixelFormat::Nv12 => {
                let uv = s * self.height + (y / 2) * s + (x / 2) * 2;
                (d[y * s + x], d[uv], d[uv + 1])
            }
            PixelFormat::I420 => {
                let chroma_stride = s.div_ceil(2);
                let u_plane = s * self.height;
                let v_plane = u_plane + chroma_stride * self.height.div_ceil(2);
                let c = (y / 2) * chroma_stride + x / 2;
                (d[y * s + x], d[u_plane + c], d[v_plane + c])
            }
            PixelFormat::Gray => (d[y * s + x], 128, 128),
            PixelFormat::Rgb => {
                rgb_to_yuv(d[y * s + x * 3], d[y * s + x * 3 + 1], d[y * s + x * 3 + 2])
            }
            PixelFormat::Bgr => {
                rgb_to_yuv(d[y * s + x * 3 + 2], d[y * s + x * 3 + 1], d[y * s + x * 3])
            }
            PixelFormat::Rgba => {
                rgb_to_yuv(d[y * s + x * 4], d[y * s + x * 4 + 1], d[y * s + x * 4 + 2])
            }
            PixelFormat::Bgra => {
                rgb_to_yuv(d[y * s + x * 4 + 2], d[y * s + x * 4 + 1], d[y * s + x * 4])
            }
        }
    }
}

/// BT.601, limited range: what a decoder assumes when the stream says nothing.
fn rgb_to_yuv(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
    let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
    let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
    (clamp_u8(y), clamp_u8(u), clamp_u8(v))
}

fn yuv_to_rgb(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let c = 298 * (i32::from(y) - 16);
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let r = (c + 409 * e + 128) >> 8;
    let g = (c - 100 * d - 208 * e + 128) >> 8;
    let b = (c + 516 * d + 128) >> 8;
    (clamp_u8(r), clamp_u8(g), clamp_u8(b))
}

fn clamp_u8(value: i32) -> u8 {
    u8::try_from(value.clamp(0, 255)).unwrap_or(u8::MAX)
}

/// The part of the source picture that has the target's aspect ratio,
/// centred: `(left, top, width, height)`.
fn centre_crop(src: (usize, usize), target: (usize, usize)) -> (usize, usize, usize, usize) {
    let (sw, sh) = src;
    let (tw, th) = target;
    if sw * th > sh * tw {
        let w = (sh * tw / th).max(1);
        ((sw - w) / 2, 0, w, sh)
    } else {
        let h = (sw * th / tw).max(1);
        (0, (sh - h) / 2, sw, h)
    }
}

/// An I420 picture with tight planes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct I420 {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) data: Vec<u8>,
}

impl I420 {
    /// Crops `frame` to `width:height`, scales it to exactly that size
    /// (nearest neighbour) and converts it. `None` when the frame's bytes
    /// don't add up or the size is odd or zero.
    pub fn from_frame(frame: &RawFrame, width: usize, height: usize) -> Option<Self> {
        if !frame.is_consistent()
            || width == 0
            || height == 0
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
        {
            return None;
        }
        let (left, top, crop_w, crop_h) = centre_crop((frame.width, frame.height), (width, height));
        let source_x: Vec<usize> = (0..width).map(|x| left + x * crop_w / width).collect();
        let source_y: Vec<usize> = (0..height).map(|y| top + y * crop_h / height).collect();
        let luma = width * height;
        let chroma_w = width / 2;
        let mut data = vec![0u8; luma * 3 / 2];
        let (y_plane, chroma) = data.split_at_mut(luma);
        let (u_plane, v_plane) = chroma.split_at_mut(luma / 4);
        for (row, &sy) in source_y.iter().enumerate() {
            for (col, &sx) in source_x.iter().enumerate() {
                let (y, u, v) = frame.yuv_at(sx, sy);
                y_plane[row * width + col] = y;
                if row % 2 == 0 && col % 2 == 0 {
                    let c = (row / 2) * chroma_w + col / 2;
                    u_plane[c] = u;
                    v_plane[c] = v;
                }
            }
        }
        Some(Self {
            width,
            height,
            data,
        })
    }

    /// A smaller BGRA copy for showing the user their own camera.
    pub fn to_preview(&self, max_width: usize, sequence: u64) -> Option<Picture> {
        let step = self.width.div_ceil(max_width.max(1)).max(1);
        let width = self.width / step;
        let height = self.height / step;
        if width == 0 || height == 0 {
            return None;
        }
        let luma = self.width * self.height;
        let chroma_w = self.width / 2;
        let mut bgra = Vec::with_capacity(width * height * 4);
        for row in 0..height {
            let sy = row * step;
            for col in 0..width {
                let sx = col * step;
                let c = (sy / 2) * chroma_w + sx / 2;
                let (r, g, b) = yuv_to_rgb(
                    self.data[sy * self.width + sx],
                    self.data[luma + c],
                    self.data[luma + luma / 4 + c],
                );
                bgra.extend_from_slice(&[b, g, r, u8::MAX]);
            }
        }
        Some(Picture {
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
            bgra: bgra.into(),
            sequence,
        })
    }
}

/// What the encoder aims for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderSettings {
    pub width: usize,
    pub height: usize,
    pub frame_rate: u32,
    pub bitrate_bps: u32,
    /// A keyframe at least this often, in frames, in case a keyframe
    /// request from the peer gets lost.
    pub keyframe_interval: u32,
}

impl EncoderSettings {
    /// A 1:1 call: 640x360 at 30 fps and 600 kbit/s. Without congestion
    /// control the rate has to fit most home uplinks with room for audio,
    /// and well inside the 2 Mbit/s our SDP offers; 360p at 600 kbit/s is
    /// a clear talking head and costs little CPU to encode in software.
    pub const CALL: Self = Self {
        width: 640,
        height: 360,
        frame_rate: 30,
        bitrate_bps: 600_000,
        keyframe_interval: 300,
    };
}

/// OpenH264, set up for real-time camera video in constrained baseline,
/// which every H.264 peer decodes.
pub struct H264Encoder {
    encoder: Encoder,
    settings: EncoderSettings,
    keyframe_pending: bool,
    started: bool,
}

impl H264Encoder {
    pub fn new(settings: EncoderSettings) -> anyhow::Result<Self> {
        if !settings.width.is_multiple_of(2) || !settings.height.is_multiple_of(2) {
            anyhow::bail!("H.264 needs an even width and height");
        }
        let config = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .profile(Profile::Baseline)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(settings.bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(settings.frame_rate as f32))
            .intra_frame_period(IntraFramePeriod::from_num_frames(
                settings.keyframe_interval,
            ));
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|e| anyhow::anyhow!("H.264 encoder: {e}"))?;
        Ok(Self {
            encoder,
            settings,
            keyframe_pending: false,
            started: false,
        })
    }

    pub fn settings(&self) -> EncoderSettings {
        self.settings
    }

    /// Makes the next encoded frame a keyframe.
    pub fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
    }

    /// The frame as an Annex B access unit; `None` when the frame can't be
    /// read or the encoder skipped it to keep to the bitrate. `at` is when
    /// it was captured, from any fixed start, so rate control sees the real
    /// gaps between frames.
    pub fn encode(&mut self, frame: &RawFrame, at: Duration) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(picture) = I420::from_frame(frame, self.settings.width, self.settings.height)
        else {
            return Ok(None);
        };
        self.encode_i420(&picture, at)
    }

    pub fn encode_i420(&mut self, picture: &I420, at: Duration) -> anyhow::Result<Option<Vec<u8>>> {
        if self.keyframe_pending && self.started {
            self.encoder.force_intra_frame();
        }
        self.keyframe_pending = false;
        let yuv = YUVBuffer::from_vec(picture.data.clone(), picture.width, picture.height);
        let stream = self
            .encoder
            .encode_at(&yuv, Timestamp::from_millis(millis(at)))
            .map_err(|e| anyhow::anyhow!("H.264 encode: {e}"))?;
        self.started = true;
        if matches!(stream.frame_type(), FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }
        let annex_b = stream.to_vec();
        Ok((!annex_b.is_empty()).then_some(annex_b))
    }
}

fn millis(at: Duration) -> u64 {
    let max = u64::try_from(i64::MAX).unwrap_or(u64::MAX);
    u64::try_from(at.as_millis()).unwrap_or(max).min(max)
}

#[cfg(test)]
mod tests {
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;

    use super::*;
    use snak_rtp::video::{NalKind, split_annex_b};

    const SMALL: EncoderSettings = EncoderSettings {
        width: 64,
        height: 48,
        frame_rate: 30,
        bitrate_bps: 200_000,
        keyframe_interval: 0,
    };

    fn frame_time(step: usize) -> Duration {
        Duration::from_millis(33 * u64::try_from(step).unwrap_or(0))
    }

    fn solid(width: usize, height: usize, format: PixelFormat, pixel: &[u8]) -> RawFrame {
        let data = pixel.repeat(width * height);
        RawFrame::tight(width, height, format, data)
    }

    fn moving(width: usize, height: usize, step: usize) -> RawFrame {
        let mut data = vec![0u8; width * height * 3];
        for y in 0..height {
            for x in 0..width {
                let i = (y * width + x) * 3;
                let inside = (x + step * 3) % width < width / 3;
                data[i] = if inside { 230 } else { 20 };
                data[i + 1] = u8::try_from((y * 255) / height).unwrap_or(0);
                data[i + 2] = 90;
            }
        }
        RawFrame::tight(width, height, PixelFormat::Rgb, data)
    }

    fn kinds(annex_b: &[u8]) -> Vec<NalKind> {
        split_annex_b(annex_b)
            .iter()
            .filter_map(|n| n.first().map(|&h| NalKind::of(h)))
            .collect()
    }

    #[test]
    fn red_converts_to_the_bt601_values() {
        let frame = solid(4, 4, PixelFormat::Rgb, &[255, 0, 0]);
        let picture = I420::from_frame(&frame, 4, 4).expect("picture");
        assert_eq!(picture.data[0], 82);
        assert_eq!(picture.data[16], 90);
        assert_eq!(picture.data[20], 240);
    }

    #[test]
    fn byte_orders_of_the_same_colour_agree() {
        let rgb = I420::from_frame(&solid(4, 2, PixelFormat::Rgb, &[10, 200, 60]), 4, 2);
        let bgr = I420::from_frame(&solid(4, 2, PixelFormat::Bgr, &[60, 200, 10]), 4, 2);
        let rgba = I420::from_frame(&solid(4, 2, PixelFormat::Rgba, &[10, 200, 60, 255]), 4, 2);
        let bgra = I420::from_frame(&solid(4, 2, PixelFormat::Bgra, &[60, 200, 10, 255]), 4, 2);
        assert!(rgb.is_some());
        assert_eq!(rgb, bgr);
        assert_eq!(rgb, rgba);
        assert_eq!(rgb, bgra);
    }

    #[test]
    fn yuyv_nv12_and_i420_keep_their_samples() {
        let yuyv = RawFrame::tight(
            2,
            2,
            PixelFormat::Yuyv,
            vec![50, 100, 60, 200, 70, 100, 80, 200],
        );
        let nv12 = RawFrame::tight(2, 2, PixelFormat::Nv12, vec![50, 60, 70, 80, 100, 200]);
        let i420 = RawFrame::tight(2, 2, PixelFormat::I420, vec![50, 60, 70, 80, 100, 200]);
        for frame in [yuyv, nv12, i420] {
            let picture = I420::from_frame(&frame, 2, 2).expect("picture");
            assert_eq!(
                picture.data,
                vec![50, 60, 70, 80, 100, 200],
                "{:?}",
                frame.format
            );
        }
    }

    #[test]
    fn odd_sizes_in_every_format_convert_without_reading_past_the_end() {
        let (width, height) = (5, 3);
        for format in [
            PixelFormat::Yuyv,
            PixelFormat::Nv12,
            PixelFormat::I420,
            PixelFormat::Rgb,
            PixelFormat::Bgr,
            PixelFormat::Rgba,
            PixelFormat::Bgra,
            PixelFormat::Gray,
        ] {
            let stride = format.min_stride(width);
            let frame = RawFrame {
                width,
                height,
                stride,
                format,
                data: vec![128; format.min_len(stride, height)],
            };
            assert!(I420::from_frame(&frame, 4, 2).is_some(), "{format:?}");
            let short = RawFrame {
                data: vec![128; format.min_len(stride, height) - 1],
                ..frame
            };
            assert!(I420::from_frame(&short, 4, 2).is_none(), "{format:?}");
        }
    }

    #[test]
    fn padded_rows_are_skipped() {
        let frame = RawFrame {
            width: 2,
            height: 2,
            stride: 8,
            format: PixelFormat::Yuyv,
            data: vec![50, 100, 60, 200, 9, 9, 9, 9, 70, 100, 80, 200, 9, 9, 9, 9],
        };
        let picture = I420::from_frame(&frame, 2, 2).expect("picture");
        assert_eq!(&picture.data[..4], &[50, 60, 70, 80]);
    }

    #[test]
    fn four_by_three_is_cropped_to_sixteen_by_nine_around_the_centre() {
        assert_eq!(centre_crop((640, 480), (640, 360)), (0, 60, 640, 360));
        assert_eq!(centre_crop((1920, 1080), (640, 360)), (0, 0, 1920, 1080));
        assert_eq!(centre_crop((1000, 360), (640, 360)), (180, 0, 640, 360));
    }

    #[test]
    fn a_larger_picture_is_scaled_to_the_target() {
        let frame = solid(1280, 720, PixelFormat::Gray, &[200]);
        let picture = I420::from_frame(&frame, 640, 360).expect("picture");
        assert_eq!((picture.width, picture.height), (640, 360));
        assert_eq!(picture.data.len(), 640 * 360 * 3 / 2);
        assert!(picture.data[..640 * 360].iter().all(|&y| y == 200));
    }

    #[test]
    fn frames_whose_bytes_dont_add_up_are_refused() {
        let short = RawFrame::tight(4, 4, PixelFormat::Rgb, vec![0; 47]);
        assert!(I420::from_frame(&short, 4, 4).is_none());
        let narrow = RawFrame {
            stride: 2,
            ..RawFrame::tight(4, 4, PixelFormat::Rgb, vec![0; 48])
        };
        assert!(I420::from_frame(&narrow, 4, 4).is_none());
        let empty = RawFrame::tight(0, 4, PixelFormat::Rgb, Vec::new());
        assert!(I420::from_frame(&empty, 4, 4).is_none());
        let fine = RawFrame::tight(4, 4, PixelFormat::Rgb, vec![0; 48]);
        assert!(I420::from_frame(&fine, 3, 4).is_none());
    }

    #[test]
    fn the_preview_is_a_smaller_bgra_copy() {
        let frame = solid(64, 48, PixelFormat::Rgb, &[255, 0, 0]);
        let picture = I420::from_frame(&frame, 64, 48).expect("picture");
        let preview = picture.to_preview(32, 7).expect("preview");
        assert_eq!(
            (preview.width, preview.height, preview.sequence),
            (32, 24, 7)
        );
        assert_eq!(preview.bgra.len(), 32 * 24 * 4);
        let pixel = &preview.bgra[..4];
        assert!(
            pixel[2] > 240 && pixel[1] < 15 && pixel[0] < 15,
            "{pixel:?}"
        );
    }

    #[test]
    fn the_first_frame_carries_its_parameter_sets_and_a_keyframe() {
        let mut encoder = H264Encoder::new(SMALL).expect("encoder");
        let unit = encoder
            .encode(&moving(64, 48, 0), frame_time(0))
            .expect("encode")
            .expect("a frame");
        let kinds = kinds(&unit);
        assert!(kinds.contains(&NalKind::Sps), "{kinds:?}");
        assert!(kinds.contains(&NalKind::Pps), "{kinds:?}");
        assert!(kinds.contains(&NalKind::Idr), "{kinds:?}");
    }

    #[test]
    fn a_requested_keyframe_comes_with_the_next_frame() {
        let mut encoder = H264Encoder::new(SMALL).expect("encoder");
        let mut later = Vec::new();
        for step in 0..4 {
            if let Some(unit) = encoder
                .encode(&moving(64, 48, step), frame_time(step))
                .expect("encode")
            {
                later = kinds(&unit);
            }
        }
        assert!(!later.contains(&NalKind::Idr), "{later:?}");
        encoder.request_keyframe();
        let unit = encoder
            .encode(&moving(64, 48, 5), frame_time(5))
            .expect("encode")
            .expect("a frame");
        assert!(kinds(&unit).contains(&NalKind::Idr));
    }

    #[test]
    fn what_comes_out_decodes_at_the_target_size() {
        let mut encoder = H264Encoder::new(SMALL).expect("encoder");
        let mut decoder = Decoder::new().expect("decoder");
        let unit = encoder
            .encode(&moving(128, 72, 0), frame_time(0))
            .expect("encode")
            .expect("a frame");
        let decoded = decoder.decode(&unit).expect("decode").expect("a picture");
        assert_eq!(decoded.dimensions(), (64, 48));
    }

    #[test]
    fn an_odd_size_is_refused_up_front() {
        let odd = EncoderSettings { width: 63, ..SMALL };
        assert!(H264Encoder::new(odd).is_err());
    }
}
