use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use wlcast_proto::AtlasSlot;

/// Owned I420 (YUV 4:2:0) frame decoded from an H.264 Access Unit.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl DecodedFrame {
    /// Sample average RGB inside a sub-rectangle of the atlas (used by tests & diagnostics).
    pub fn sample_rect_avg_rgb(&self, slot: &AtlasSlot) -> (u8, u8, u8) {
        let x0 = (slot.x as usize).min(self.width);
        let y0 = (slot.y as usize).min(self.height);
        let x1 = (x0 + slot.w as usize).min(self.width);
        let y1 = (y0 + slot.h as usize).min(self.height);
        let mut sr = 0u64;
        let mut sg = 0u64;
        let mut sb = 0u64;
        let mut count = 0u64;
        let half_w = self.width / 2;
        for py in (y0..y1).step_by(4) {
            let cy = py / 2;
            for px in (x0..x1).step_by(4) {
                let yv = self.y[py * self.width + px] as i32;
                let uv = self.u[cy * half_w + px / 2] as i32;
                let vv = self.v[cy * half_w + px / 2] as i32;
                let (r, g, b) = yuv_to_rgb(yv, uv, vv);
                sr += r as u64;
                sg += g as u64;
                sb += b as u64;
                count += 1;
            }
        }
        if count == 0 {
            return (0, 0, 0);
        }
        ((sr / count) as u8, (sg / count) as u8, (sb / count) as u8)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DecoderKind {
    #[default]
    Auto,
    MediaFoundation,
    VideoToolbox,
    OpenH264,
}

impl std::str::FromStr for DecoderKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(DecoderKind::Auto),
            "mf" | "mediafoundation" | "mf-h264" => Ok(DecoderKind::MediaFoundation),
            "vt" | "videotoolbox" | "vt-h264" => Ok(DecoderKind::VideoToolbox),
            "hw" => {
                #[cfg(target_os = "macos")]
                {
                    Ok(DecoderKind::VideoToolbox)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    Ok(DecoderKind::MediaFoundation)
                }
            }
            "openh264" | "sw" | "software" => Ok(DecoderKind::OpenH264),
            other => Err(format!(
                "invalid --decoder '{other}' (expected auto|mf|vt|openh264)"
            )),
        }
    }
}

pub trait VideoDecoder: Send {
    fn name(&self) -> &'static str;
    fn decode_annexb(&mut self, annexb: &[u8]) -> Result<Option<DecodedFrame>, String>;
}

/// Create the requested H.264 decoder backend.
/// - On Windows, `DecoderKind::Auto` prefers Media Foundation (`mf-h264`) and falls back to OpenH264.
/// - On macOS, `DecoderKind::Auto` prefers VideoToolbox (`vt-h264`) and falls back to OpenH264.
pub fn create_decoder(kind: DecoderKind) -> Result<Box<dyn VideoDecoder>, String> {
    match kind {
        DecoderKind::Auto => {
            #[cfg(target_os = "windows")]
            {
                match crate::mf_decoder::MfH264Decoder::new() {
                    Ok(dec) => return Ok(Box::new(dec)),
                    Err(e) => {
                        tracing::warn!("mf-h264 unavailable ({e}), falling back to OpenH264");
                    }
                }
            }
            #[cfg(target_os = "macos")]
            {
                match crate::vt_decoder::VtH264Decoder::new() {
                    Ok(dec) => return Ok(Box::new(dec)),
                    Err(e) => {
                        tracing::warn!("vt-h264 unavailable ({e}), falling back to OpenH264");
                    }
                }
            }
            Ok(Box::new(OpenH264Decoder::new()?))
        }
        DecoderKind::MediaFoundation => {
            #[cfg(target_os = "windows")]
            {
                Ok(Box::new(crate::mf_decoder::MfH264Decoder::new()?))
            }
            #[cfg(not(target_os = "windows"))]
            {
                Err("Media Foundation decoder is only supported on Windows".into())
            }
        }
        DecoderKind::VideoToolbox => {
            #[cfg(target_os = "macos")]
            {
                Ok(Box::new(crate::vt_decoder::VtH264Decoder::new()?))
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err("VideoToolbox decoder is only supported on macOS".into())
            }
        }
        DecoderKind::OpenH264 => Ok(Box::new(OpenH264Decoder::new()?)),
    }
}

pub struct OpenH264Decoder {
    decoder: Decoder,
}

impl OpenH264Decoder {
    pub fn new() -> Result<Self, String> {
        let decoder = Decoder::new().map_err(|e| format!("openh264 decoder init failed: {e}"))?;
        Ok(Self { decoder })
    }
}

impl VideoDecoder for OpenH264Decoder {
    fn name(&self) -> &'static str {
        "openh264 (CPU)"
    }

    fn decode_annexb(&mut self, annexb: &[u8]) -> Result<Option<DecodedFrame>, String> {
        let mut latest = None;
        let mut last_err: Option<String> = None;
        for nalu in openh264::nal_units(annexb) {
            match self.decoder.decode(nalu) {
                Ok(Some(yuv)) => {
                    let (w, h) = yuv.dimensions();
                    let (sy, su, sv) = yuv.strides();
                    let half_w = w / 2;
                    let half_h = h / 2;

                    let mut y_buf = Vec::with_capacity(w * h);
                    let y_src = yuv.y();
                    for row in 0..h {
                        y_buf.extend_from_slice(&y_src[row * sy..row * sy + w]);
                    }

                    let mut u_buf = Vec::with_capacity(half_w * half_h);
                    let u_src = yuv.u();
                    for row in 0..half_h {
                        u_buf.extend_from_slice(&u_src[row * su..row * su + half_w]);
                    }

                    let mut v_buf = Vec::with_capacity(half_w * half_h);
                    let v_src = yuv.v();
                    for row in 0..half_h {
                        v_buf.extend_from_slice(&v_src[row * sv..row * sv + half_w]);
                    }

                    latest = Some(DecodedFrame {
                        width: w,
                        height: h,
                        y: y_buf,
                        u: u_buf,
                        v: v_buf,
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::debug!("openh264 nalu decode warning: {e}");
                    last_err = Some(e.to_string());
                }
            }
        }
        if latest.is_none() {
            if let Some(err) = last_err {
                return Err(err);
            }
        }
        Ok(latest)
    }
}

/// Convert only the requested `AtlasSlot` rectangle directly into a `softbuffer` 0x00RRGGBB buffer,
/// scaling via nearest-neighbor if the local window surface size differs slightly from the slot.
pub fn blit_slot_to_xrgb8888(
    frame: &DecodedFrame,
    slot: &AtlasSlot,
    dst: &mut [u32],
    dst_w: usize,
    dst_h: usize,
) {
    if dst_w == 0 || dst_h == 0 || slot.w == 0 || slot.h == 0 {
        return;
    }
    let sx0 = slot.x as usize;
    let sy0 = slot.y as usize;
    let sw = slot.w as usize;
    let sh = slot.h as usize;
    let half_w = frame.width / 2;

    for dy in 0..dst_h {
        let src_y = (sy0 + (dy * sh) / dst_h).min(frame.height.saturating_sub(1));
        let cy = src_y / 2;
        let y_row = src_y * frame.width;
        let uv_row = cy * half_w;
        let dst_row = dy * dst_w;

        for dx in 0..dst_w {
            let src_x = (sx0 + (dx * sw) / dst_w).min(frame.width.saturating_sub(1));
            let yv = frame.y[y_row + src_x] as i32;
            let uv = frame.u[uv_row + src_x / 2] as i32;
            let vv = frame.v[uv_row + src_x / 2] as i32;
            let (r, g, b) = yuv_to_rgb(yv, uv, vv);
            dst[dst_row + dx] = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        }
    }
}

#[inline]
fn yuv_to_rgb(y: i32, u: i32, v: i32) -> (u8, u8, u8) {
    let c = (y - 16).max(0);
    let d = u - 128;
    let e = v - 128;
    let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
    let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
    let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
    (r, g, b)
}

#[cfg(all(test, any(target_os = "macos", target_os = "windows")))]
pub(crate) struct TestOpenH264Encoder {
    encoder: openh264::encoder::Encoder,
    yuv: openh264::formats::YUVBuffer,
    w: usize,
    h: usize,
}

#[cfg(all(test, any(target_os = "macos", target_os = "windows")))]
impl TestOpenH264Encoder {
    pub(crate) fn new(w: usize, h: usize, fps: u32, bitrate_bps: u32) -> Result<Self, String> {
        use openh264::encoder::{
            BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod,
            RateControlMode, UsageType,
        };
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::ScreenContentRealTime)
            .complexity(Complexity::Medium)
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps.max(1) * 3))
            .skip_frames(false);
        let encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
            .map_err(|e| format!("openh264 encoder init failed: {e}"))?;
        let yuv = openh264::formats::YUVBuffer::new(w, h);
        Ok(Self { encoder, yuv, w, h })
    }

    pub(crate) fn encode_rgba(&mut self, rgba: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
        if w != self.w || h != self.h {
            self.w = w;
            self.h = h;
            self.yuv = openh264::formats::YUVBuffer::new(w, h);
        }
        let src = openh264::formats::RgbaSliceU8::new(rgba, (w, h));
        self.yuv.read_rgb(src);
        let bitstream = self
            .encoder
            .encode(&self.yuv)
            .map_err(|e| format!("openh264 encode failed: {e}"))?;
        Ok(bitstream.to_vec())
    }
}
