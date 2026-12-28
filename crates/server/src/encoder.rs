use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode};
use openh264::formats::YUVBuffer;
use openh264::OpenH264API;

pub trait VideoEncoder: Send {
    fn encode_rgba(&mut self, rgba: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String>;
    fn force_keyframe(&mut self);
}

pub struct OpenH264Encoder {
    encoder: Encoder,
    yuv: YUVBuffer,
    w: usize,
    h: usize,
}

impl OpenH264Encoder {
    pub fn new(w: usize, h: usize, fps: u32, bitrate_bps: u32) -> Result<Self, String> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(false);

        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|e| format!("openh264 encoder init failed: {e}"))?;
        let yuv = YUVBuffer::new(w, h);
        Ok(Self { encoder, yuv, w, h })
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn encode_rgba(&mut self, rgba: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
        if w != self.w || h != self.h {
            self.w = w;
            self.h = h;
            self.yuv = YUVBuffer::new(w, h);
        }
        let src = openh264::formats::RgbaSliceU8::new(rgba, (w, h));
        self.yuv.read_rgb(src);
        let bitstream = self
            .encoder
            .encode(&self.yuv)
            .map_err(|e| format!("openh264 encode failed: {e}"))?;
        Ok(bitstream.to_vec())
    }

    fn force_keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }
}
