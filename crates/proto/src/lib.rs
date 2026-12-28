use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u8 = 1;

pub const DC_CTRL: &str = "dc-ctrl";
pub const DC_INPUT: &str = "dc-input";
pub const DC_POINTER: &str = "dc-pointer";
pub const DC_BULK: &str = "dc-bulk";

/// Fixed 16-byte UUID for Seam H.264 SEI User Data Unregistered (payloadType = 5).
/// Carries the exact `layout_epoch: u32` inside each encoded video Access Unit.
pub const SEAM_EPOCH_SEI_UUID: [u8; 16] = [
    0x53, 0x45, 0x41, 0x4d, // "SEAM"
    0x45, 0x50, 0x4f, 0x43, // "EPOC"
    0x48, 0x56, 0x30, 0x31, // "HV01"
    0xa7, 0x3c, 0x91, 0xe4,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChromaFormat {
    Yuv420,
    Yuv444,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowKind {
    Toplevel,
    Popup,
    Menu,
    Tooltip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageEncoding {
    WebpLossless,
    WebpLossy,
    Png,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowMeta {
    pub win_id: u32,
    pub kind: WindowKind,
    pub parent_id: Option<u32>,
    pub rel_x: i32,
    pub rel_y: i32,
    pub w: u16,
    pub h: u16,
    pub scale: f32,
    pub title: String,
    pub app_id: String,
    pub accept_focus: bool,
    pub input_region: Option<Vec<Rect>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowMetaPatch {
    pub win_id: u32,
    pub rel_x: Option<i32>,
    pub rel_y: Option<i32>,
    pub w: Option<u16>,
    pub h: Option<u16>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtlasSlot {
    pub win_id: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub w: u16,
    pub h: u16,
    pub scale: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum S2C {
    ServerHello {
        session_id: u64,
        video_codec: VideoCodec,
        chroma: ChromaFormat,
        supports_audio: bool,
    },
    WindowCreate(WindowMeta),
    WindowUpdate(WindowMetaPatch),
    WindowDestroy {
        win_id: u32,
    },
    AtlasLayout {
        epoch: u32,
        atlas_w: u16,
        atlas_h: u16,
        slots: Vec<AtlasSlot>,
    },
    DirectFrame {
        win_id: u32,
        w: u16,
        h: u16,
        encoding: ImageEncoding,
        bytes: Vec<u8>,
    },
    LosslessPatch {
        win_id: u32,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        encoding: ImageEncoding,
        bytes: Vec<u8>,
    },
    ImeState {
        win_id: u32,
        enabled: bool,
        cursor_rect: Rect,
    },
    ClipboardUpdate {
        text: String,
    },
    Pong {
        seq: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum C2S {
    ClientHello {
        supported_codecs: Vec<(VideoCodec, ChromaFormat)>,
        displays: Vec<DisplayInfo>,
        resume_session_id: Option<u64>,
    },
    WindowMove {
        win_id: u32,
        x: i32,
        y: i32,
    },
    WindowResize {
        win_id: u32,
        w: u16,
        h: u16,
        scale: f32,
    },
    WindowFocus {
        win_id: u32,
        focused: bool,
    },
    WindowClose {
        win_id: u32,
    },
    PointerMove {
        win_id: u32,
        x: f32,
        y: f32,
    },
    PointerButton {
        win_id: u32,
        button: u32,
        pressed: bool,
    },
    PointerScroll {
        win_id: u32,
        dx: f32,
        dy: f32,
    },
    KeyEvent {
        keycode: u32,
        pressed: bool,
        modifiers: u16,
    },
    ImePreedit {
        win_id: u32,
        text: String,
        cursor: Option<(u32, u32)>,
    },
    ImeCommit {
        win_id: u32,
        text: String,
    },
    ClipboardUpdate {
        text: String,
    },
    Ping {
        seq: u64,
    },
}

#[derive(Debug)]
pub enum ProtoError {
    Empty,
    UnsupportedVersion(u8),
    Codec(postcard::Error),
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoError::Empty => write!(f, "empty protocol frame"),
            ProtoError::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            ProtoError::Codec(e) => write!(f, "postcard codec error: {e}"),
        }
    }
}

impl std::error::Error for ProtoError {}

pub fn encode_s2c(msg: &S2C) -> Result<Vec<u8>, ProtoError> {
    let mut out = vec![PROTOCOL_VERSION];
    let payload = postcard::to_allocvec(msg).map_err(ProtoError::Codec)?;
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_s2c(bytes: &[u8]) -> Result<S2C, ProtoError> {
    let (&ver, rest) = bytes.split_first().ok_or(ProtoError::Empty)?;
    if ver != PROTOCOL_VERSION {
        return Err(ProtoError::UnsupportedVersion(ver));
    }
    postcard::from_bytes(rest).map_err(ProtoError::Codec)
}

pub fn encode_c2s(msg: &C2S) -> Result<Vec<u8>, ProtoError> {
    let mut out = vec![PROTOCOL_VERSION];
    let payload = postcard::to_allocvec(msg).map_err(ProtoError::Codec)?;
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_c2s(bytes: &[u8]) -> Result<C2S, ProtoError> {
    let (&ver, rest) = bytes.split_first().ok_or(ProtoError::Empty)?;
    if ver != PROTOCOL_VERSION {
        return Err(ProtoError::UnsupportedVersion(ver));
    }
    postcard::from_bytes(rest).map_err(ProtoError::Codec)
}

/// Build an Annex-B H.264 SEI NALU (user_data_unregistered, type=5) carrying `layout_epoch`.
/// Uses emulation-prevention byte escaping (0x00 0x00 0x03) so it is 100% H.264 compliant.
pub fn build_epoch_sei_nalu(epoch: u32) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(2 + 16 + 4 + 1);
    rbsp.push(5); // payloadType = user_data_unregistered
    rbsp.push(20); // payloadSize = 16 (UUID) + 4 (u32 BE)
    rbsp.extend_from_slice(&SEAM_EPOCH_SEI_UUID);
    rbsp.extend_from_slice(&epoch.to_be_bytes());
    rbsp.push(0x80); // rbsp_trailing_bits

    let mut out = Vec::with_capacity(4 + 1 + rbsp.len() + 4);
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x06]); // Start code + NALU header (type 6 = SEI)
    let mut zero_count = 0u8;
    for b in rbsp {
        if zero_count == 2 && b <= 3 {
            out.push(0x03);
            zero_count = 0;
        }
        out.push(b);
        if b == 0 {
            zero_count = zero_count.saturating_add(1);
        } else {
            zero_count = 0;
        }
    }
    out
}

/// Scan an Annex-B H.264 Access Unit and extract the `layout_epoch` from Seam's SEI NALU if present.
pub fn extract_epoch_from_annexb(annexb: &[u8]) -> Option<u32> {
    let mut i = 0;
    while i + 4 < annexb.len() {
        let start_len = if annexb[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if annexb[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        let nalu_start = i + start_len;
        if nalu_start >= annexb.len() {
            break;
        }
        let mut nalu_end = nalu_start + 1;
        while nalu_end + 2 < annexb.len() {
            if annexb[nalu_end] == 0
                && annexb[nalu_end + 1] == 0
                && (annexb[nalu_end + 2] == 1
                    || (nalu_end + 3 < annexb.len()
                        && annexb[nalu_end + 2] == 0
                        && annexb[nalu_end + 3] == 1))
            {
                break;
            }
            nalu_end += 1;
        }
        if nalu_end + 2 >= annexb.len() {
            nalu_end = annexb.len();
        }

        let nalu = &annexb[nalu_start..nalu_end];
        if !nalu.is_empty() && (nalu[0] & 0x1f) == 6 {
            let rbsp = unescape_rbsp(&nalu[1..]);
            if rbsp.len() >= 22
                && rbsp[0] == 5
                && rbsp[1] == 20
                && rbsp[2..18] == SEAM_EPOCH_SEI_UUID
            {
                let epoch = u32::from_be_bytes([rbsp[18], rbsp[19], rbsp[20], rbsp[21]]);
                return Some(epoch);
            }
        }
        i = nalu_end;
    }
    None
}

fn unescape_rbsp(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zero_count = 0u8;
    for &b in ebsp {
        if zero_count == 2 && b == 0x03 {
            zero_count = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zero_count = zero_count.saturating_add(1);
        } else {
            zero_count = 0;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_s2c_and_c2s() {
        let msg = S2C::AtlasLayout {
            epoch: 42,
            atlas_w: 1280,
            atlas_h: 720,
            slots: vec![AtlasSlot {
                win_id: 1,
                x: 0,
                y: 0,
                w: 640,
                h: 480,
            }],
        };
        let bytes = encode_s2c(&msg).unwrap();
        assert_eq!(bytes[0], PROTOCOL_VERSION);
        assert_eq!(decode_s2c(&bytes).unwrap(), msg);

        let cmsg = C2S::PointerButton {
            win_id: 7,
            button: 1,
            pressed: true,
        };
        let cbytes = encode_c2s(&cmsg).unwrap();
        assert_eq!(decode_c2s(&cbytes).unwrap(), cmsg);
    }

    #[test]
    fn sei_epoch_roundtrip_with_emulation_prevention() {
        // Test epochs that trigger 0x00 0x00 0x00..0x03 emulation prevention
        for epoch in [0u32, 1, 2, 3, 0x0000_0001, 0x0000_0300, 0xdead_beef, u32::MAX] {
            let mut au = build_epoch_sei_nalu(epoch);
            au.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]); // fake IDR
            assert_eq!(extract_epoch_from_annexb(&au), Some(epoch));
        }
    }
}
