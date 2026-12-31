use crate::decoder::DecodedFrame;

/// Convert an NV12 frame (Y plane followed by interleaved UV plane) into planar I420 (`DecodedFrame`),
/// cropping to `(visible_w, visible_h)` when the coded surface has macroblock padding (e.g. 1088 -> 1080).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn nv12_to_i420(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    visible_w: usize,
    visible_h: usize,
) -> Result<DecodedFrame, String> {
    if visible_w == 0 || visible_h == 0 {
        return Err(format!("invalid NV12 dimensions {visible_w}x{visible_h}"));
    }
    let w = visible_w & !1;
    let h = visible_h & !1;
    if w == 0 || h == 0 {
        return Err(format!("NV12 dimensions too small after even-align: {visible_w}x{visible_h}"));
    }
    let half_w = w / 2;
    let half_h = h / 2;

    if y_stride < w {
        return Err(format!("NV12 Y stride {y_stride} < width {w}"));
    }
    if uv_stride < w {
        return Err(format!("NV12 UV stride {uv_stride} < width {w}"));
    }
    let required_y = (h - 1)
        .checked_mul(y_stride)
        .and_then(|v| v.checked_add(w))
        .ok_or_else(|| "NV12 Y size overflow".to_string())?;
    let required_uv = (half_h - 1)
        .checked_mul(uv_stride)
        .and_then(|v| v.checked_add(w))
        .ok_or_else(|| "NV12 UV size overflow".to_string())?;
    if y_plane.len() < required_y {
        return Err(format!(
            "NV12 Y buffer too short: {} < {required_y}",
            y_plane.len()
        ));
    }
    if uv_plane.len() < required_uv {
        return Err(format!(
            "NV12 UV buffer too short: {} < {required_uv}",
            uv_plane.len()
        ));
    }

    let mut y = Vec::with_capacity(w * h);
    for row in 0..h {
        let start = row * y_stride;
        y.extend_from_slice(&y_plane[start..start + w]);
    }

    let mut u = Vec::with_capacity(half_w * half_h);
    let mut v = Vec::with_capacity(half_w * half_h);
    for row in 0..half_h {
        let row_slice = &uv_plane[row * uv_stride..row * uv_stride + w];
        for pair in row_slice.chunks_exact(2) {
            u.push(pair[0]);
            v.push(pair[1]);
        }
    }

    Ok(DecodedFrame {
        width: w,
        height: h,
        y,
        u,
        v,
    })
}

/// Convert a planar IYUV/I420 buffer with arbitrary row stride and coded height into `DecodedFrame`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn iyuv_to_i420(
    buf: &[u8],
    y_stride: usize,
    coded_h: usize,
    visible_w: usize,
    visible_h: usize,
) -> Result<DecodedFrame, String> {
    let w = visible_w & !1;
    let h = visible_h & !1;
    if w == 0 || h == 0 || coded_h < h || y_stride < w {
        return Err(format!(
            "invalid IYUV geometry {visible_w}x{visible_h} stride={y_stride} coded_h={coded_h}"
        ));
    }
    let half_w = w / 2;
    let half_h = h / 2;
    let uv_stride = y_stride / 2;
    let coded_half_h = coded_h / 2;

    let y_bytes = y_stride
        .checked_mul(coded_h)
        .ok_or_else(|| "IYUV Y plane overflow".to_string())?;
    let uv_bytes = uv_stride
        .checked_mul(coded_half_h)
        .ok_or_else(|| "IYUV UV plane overflow".to_string())?;
    let total = y_bytes
        .checked_add(uv_bytes.saturating_mul(2))
        .ok_or_else(|| "IYUV total size overflow".to_string())?;
    if buf.len() < total {
        return Err(format!("IYUV buffer too short: {} < {total}", buf.len()));
    }

    let mut y = Vec::with_capacity(w * h);
    for row in 0..h {
        let start = row * y_stride;
        y.extend_from_slice(&buf[start..start + w]);
    }
    let u_base = y_bytes;
    let mut u = Vec::with_capacity(half_w * half_h);
    for row in 0..half_h {
        let start = u_base + row * uv_stride;
        u.extend_from_slice(&buf[start..start + half_w]);
    }
    let v_base = y_bytes + uv_bytes;
    let mut v = Vec::with_capacity(half_w * half_h);
    for row in 0..half_h {
        let start = v_base + row * uv_stride;
        v.extend_from_slice(&buf[start..start + half_w]);
    }

    Ok(DecodedFrame {
        width: w,
        height: h,
        y,
        u,
        v,
    })
}

#[cfg(target_os = "windows")]
mod win {
    use std::mem::ManuallyDrop;
    use std::sync::OnceLock;

    use windows::core::{GUID, Interface};
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample,
        IMFTransform, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
        MFCreateSample, MFStartup, MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_IYUV,
        MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFSTARTUP_LITE,
        MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
        MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_VERSION,
        MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };

    use super::{iyuv_to_i420, nv12_to_i420};
    use crate::decoder::{DecodedFrame, VideoDecoder};

    /// Microsoft Inbox H.264 Video Decoder MFT (`{62CE7E72-4C71-4D20-B15D-452831A87D9D}`).
    const CLSID_MSH264_DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);
    /// `CODECAPI_AVLowLatencyMode` (`{9C27891A-ED7A-40E1-88E8-B22727A024EE}`).
    const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
        GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

    static MF_INIT: OnceLock<Result<(), String>> = OnceLock::new();

    fn ensure_mf_started() -> Result<(), String> {
        MF_INIT
            .get_or_init(|| unsafe {
                // Keep Media Foundation initialized for the lifetime of the process so
                // per-session reconnects never tear down global MF worker queues.
                MFStartup(MF_VERSION, MFSTARTUP_LITE)
                    .map_err(|e| format!("MFStartup failed: {e}"))
            })
            .clone()
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum OutputFormat {
        Nv12,
        Iyuv,
    }

    struct StagingSurface {
        tex: ID3D11Texture2D,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    }

    pub struct MfH264Decoder {
        mft: ManuallyDrop<IMFTransform>,
        d3d_device: Option<ID3D11Device>,
        d3d_context: Option<ID3D11DeviceContext>,
        _dxgi_manager: Option<IMFDXGIDeviceManager>,
        staging: Option<StagingSurface>,
        d3d11_active: bool,
        output_format: OutputFormat,
        coded_w: usize,
        coded_h: usize,
        visible_w: usize,
        visible_h: usize,
        default_stride: usize,
        frame_pts_100ns: i64,
        com_init_thread: Option<std::thread::ThreadId>,
    }

    // Safety: COM is initialized in MTA (`COINIT_MULTITHREADED`) and `ID3D11Multithread`
    // protection is enabled on the D3D11 device; `MfH264Decoder` is accessed exclusively
    // through `&mut self` on the WebRTC decoder thread.
    unsafe impl Send for MfH264Decoder {}

    impl MfH264Decoder {
        pub fn new() -> Result<Self, String> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let com_initialized = if hr == S_OK || hr == S_FALSE {
                true
            } else if hr == RPC_E_CHANGED_MODE {
                false
            } else {
                return Err(format!("CoInitializeEx failed: 0x{:08x}", hr.0 as u32));
            };

            match Self::init_inner(com_initialized) {
                Ok(dec) => Ok(dec),
                Err(e) => {
                    if com_initialized {
                        unsafe { CoUninitialize() };
                    }
                    Err(e)
                }
            }
        }

        fn init_inner(com_initialized: bool) -> Result<Self, String> {
            ensure_mf_started()?;

            let mft: IMFTransform = unsafe {
                CoCreateInstance(&CLSID_MSH264_DECODER_MFT, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("CoCreateInstance(MSH264DecoderMFT) failed: {e}"))?
            };

            // Enable low-latency decoding (no B-frame reordering delay) and probe D3D11 DXVA awareness.
            let mut d3d11_aware = false;
            if let Ok(attrs) = unsafe { mft.GetAttributes() } {
                let _ = unsafe { attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 1) };
                if let Ok(val) = unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) } {
                    d3d11_aware = val != 0;
                }
            }

            // Try to attach a hardware D3D11 device manager for DXVA GPU H.264 decoding.
            let mut d3d_device = None;
            let mut d3d_context = None;
            let mut dxgi_manager = None;
            let mut d3d11_active = false;

            if d3d11_aware {
                if let Ok((dev, ctx, mgr)) = Self::try_create_d3d11_manager() {
                    let set_res = unsafe {
                        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                    };
                    if set_res.is_ok() {
                        d3d_device = Some(dev);
                        d3d_context = Some(ctx);
                        dxgi_manager = Some(mgr);
                        d3d11_active = true;
                    } else {
                        tracing::debug!(
                            "mf-h264: MFT_MESSAGE_SET_D3D_MANAGER declined ({set_res:?}), using SW MFT"
                        );
                    }
                }
            }

            // Configure H.264 Annex-B input media type.
            let input_mt: IMFMediaType = unsafe {
                MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))?
            };
            unsafe {
                input_mt
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| format!("SetGUID(MAJOR_TYPE) failed: {e}"))?;
                input_mt
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                    .map_err(|e| format!("SetGUID(H264) failed: {e}"))?;
                input_mt
                    .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| format!("SetUINT32(INTERLACE_MODE) failed: {e}"))?;
                mft.SetInputType(0, &input_mt, 0)
                    .map_err(|e| format!("SetInputType(H264) failed: {e}"))?;
            }

            let mut dec = Self {
                mft: ManuallyDrop::new(mft),
                d3d_device,
                d3d_context,
                _dxgi_manager: dxgi_manager,
                staging: None,
                d3d11_active,
                output_format: OutputFormat::Nv12,
                coded_w: 0,
                coded_h: 0,
                visible_w: 0,
                visible_h: 0,
                default_stride: 0,
                frame_pts_100ns: 0,
                com_init_thread: None,
            };

            dec.configure_output_type()?;
            dec.com_init_thread = com_initialized.then(|| std::thread::current().id());

            unsafe {
                let _ = dec
                    .mft
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = dec
                    .mft
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            tracing::info!("mf-h264: initialized ({})", dec.name());
            Ok(dec)
        }

        fn try_create_d3d11_manager()
        -> Result<(ID3D11Device, ID3D11DeviceContext, IMFDXGIDeviceManager), String> {
            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut context = None;
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    windows::Win32::Foundation::HMODULE::default(),
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
            }
            let device = device.ok_or("D3D11CreateDevice returned null device")?;
            let context = context.ok_or("D3D11CreateDevice returned null context")?;

            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                unsafe {
                    let _ = mt.SetMultithreadProtected(true);
                }
            }

            let mut reset_token = 0u32;
            let mut manager = None;
            unsafe {
                MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)
                    .map_err(|e| format!("MFCreateDXGIDeviceManager failed: {e}"))?;
            }
            let manager = manager.ok_or("MFCreateDXGIDeviceManager returned null")?;
            unsafe {
                manager
                    .ResetDevice(&device, reset_token)
                    .map_err(|e| format!("IMFDXGIDeviceManager::ResetDevice failed: {e}"))?;
            }
            Ok((device, context, manager))
        }

        fn configure_output_type(&mut self) -> Result<(), String> {
            let mut chosen: Option<(IMFMediaType, OutputFormat)> = None;
            for idx in 0..32u32 {
                let mt = match unsafe { self.mft.GetOutputAvailableType(0, idx) } {
                    Ok(mt) => mt,
                    Err(_) => break,
                };
                let subtype = match unsafe { mt.GetGUID(&MF_MT_SUBTYPE) } {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                if subtype == MFVideoFormat_NV12 {
                    chosen = Some((mt, OutputFormat::Nv12));
                    break;
                }
                if subtype == MFVideoFormat_IYUV && chosen.is_none() {
                    chosen = Some((mt, OutputFormat::Iyuv));
                }
            }

            let (mt, fmt) = chosen.ok_or("MSH264DecoderMFT offers neither NV12 nor IYUV output")?;
            unsafe {
                self.mft
                    .SetOutputType(0, &mt, 0)
                    .map_err(|e| format!("SetOutputType failed: {e}"))?;
            }
            self.output_format = fmt;
            self.refresh_output_geometry(&mt);
            Ok(())
        }

        fn refresh_output_geometry(&mut self, mt: &IMFMediaType) {
            if let Ok(packed) = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) } {
                let w = (packed >> 32) as usize;
                let h = (packed & 0xFFFF_FFFF) as usize;
                if w > 0 && h > 0 {
                    self.coded_w = w;
                    self.coded_h = h;
                    self.visible_w = w;
                    self.visible_h = h;
                }
            }
            // Read MFVideoArea (16 bytes: OffsetX(4), OffsetY(4), Area.cx(4), Area.cy(4))
            // so 1080p streams coded as 1920x1088 crop cleanly to 1920x1080.
            let mut area_bytes = [0u8; 16];
            if unsafe { mt.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area_bytes, None) }.is_ok()
            {
                let cx = i32::from_le_bytes([
                    area_bytes[8],
                    area_bytes[9],
                    area_bytes[10],
                    area_bytes[11],
                ]);
                let cy = i32::from_le_bytes([
                    area_bytes[12],
                    area_bytes[13],
                    area_bytes[14],
                    area_bytes[15],
                ]);
                if cx > 0 && cy > 0 {
                    self.visible_w = cx as usize;
                    self.visible_h = cy as usize;
                }
            }
            self.default_stride = 0;
            if let Ok(stride_u32) = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
                let stride_i32 = stride_u32 as i32;
                if stride_i32 != 0 {
                    self.default_stride = stride_i32.unsigned_abs() as usize;
                }
            }
            if self.default_stride < self.coded_w {
                self.default_stride = self.coded_w;
            }
        }

        fn build_input_sample(&mut self, annexb: &[u8]) -> Result<IMFSample, String> {
            let buf: IMFMediaBuffer = unsafe {
                MFCreateMemoryBuffer(annexb.len() as u32)
                    .map_err(|e| format!("MFCreateMemoryBuffer failed: {e}"))?
            };
            unsafe {
                let mut ptr = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None)
                    .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
                std::ptr::copy_nonoverlapping(annexb.as_ptr(), ptr, annexb.len());
                let _ = buf.Unlock();
                buf.SetCurrentLength(annexb.len() as u32)
                    .map_err(|e| format!("SetCurrentLength failed: {e}"))?;
            }
            let sample: IMFSample = unsafe {
                MFCreateSample().map_err(|e| format!("MFCreateSample failed: {e}"))?
            };
            unsafe {
                sample
                    .AddBuffer(&buf)
                    .map_err(|e| format!("IMFSample::AddBuffer failed: {e}"))?;
                let _ = sample.SetSampleTime(self.frame_pts_100ns);
                let _ = sample.SetSampleDuration(166_667);
            }
            self.frame_pts_100ns = self.frame_pts_100ns.saturating_add(166_667);
            Ok(sample)
        }

        fn drain_output(&mut self) -> Result<Option<DecodedFrame>, String> {
            let mut latest: Option<DecodedFrame> = None;

            for _ in 0..8 {
                let stream_info = unsafe {
                    self.mft
                        .GetOutputStreamInfo(0)
                        .map_err(|e| format!("GetOutputStreamInfo failed: {e}"))?
                };
                let mft_provides_sample = (stream_info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                    != 0;

                let caller_sample = if mft_provides_sample {
                    None
                } else {
                    let sz = stream_info.cbSize.max(1);
                    let mb = unsafe {
                        MFCreateMemoryBuffer(sz)
                            .map_err(|e| format!("MFCreateMemoryBuffer(out) failed: {e}"))?
                    };
                    let s = unsafe {
                        MFCreateSample()
                            .map_err(|e| format!("MFCreateSample(out) failed: {e}"))?
                    };
                    unsafe {
                        s.AddBuffer(&mb)
                            .map_err(|e| format!("AddBuffer(out) failed: {e}"))?;
                    }
                    Some(s)
                };

                let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(caller_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                };
                let mut status = 0u32;
                let res = unsafe {
                    self.mft
                        .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
                };

                // Always reclaim ManuallyDrop COM handles so nothing leaks on either Ok or Err.
                let sample_opt = ManuallyDrop::into_inner(out_buf.pSample);
                let _events_opt = ManuallyDrop::into_inner(out_buf.pEvents);

                match res {
                    Ok(()) => {
                        if let Some(sample) = sample_opt {
                            latest = Some(self.extract_frame(&sample)?);
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.configure_output_type()?;
                        // Continue draining so the newly formatted frame is returned immediately.
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        break;
                    }
                    Err(e) => {
                        return Err(format!("ProcessOutput failed: {e}"));
                    }
                }
            }

            Ok(latest)
        }

        fn extract_frame(&mut self, sample: &IMFSample) -> Result<DecodedFrame, String> {
            let media_buf: IMFMediaBuffer = unsafe {
                sample
                    .ConvertToContiguousBuffer()
                    .map_err(|e| format!("ConvertToContiguousBuffer failed: {e}"))?
            };

            // Path 1: D3D11 DXVA GPU texture via IMFDXGIBuffer -> staging readback.
            if let Ok(dxgi_buf) = media_buf.cast::<IMFDXGIBuffer>() {
                if self.d3d_device.is_some() && self.d3d_context.is_some() {
                    return self.extract_d3d11_frame(&dxgi_buf);
                }
            }

            // Refresh geometry from current output type if not yet populated.
            if self.visible_w == 0 || self.visible_h == 0 {
                if let Ok(mt) = unsafe { self.mft.GetOutputCurrentType(0) } {
                    self.refresh_output_geometry(&mt);
                }
            }

            let vis_w = self.visible_w;
            let vis_h = self.visible_h;
            let coded_h = self.coded_h.max(vis_h);

            // Path 2: IMF2DBuffer (zero-copy 2D surface pitch).
            if let Ok(buf2d) = media_buf.cast::<IMF2DBuffer>() {
                let mut scanline0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                if unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }.is_ok() {
                    let result = if !scanline0.is_null() && pitch > 0 {
                        let stride = pitch as usize;
                        let total_len = match self.output_format {
                            OutputFormat::Nv12 => stride
                                .checked_mul(coded_h + coded_h / 2)
                                .ok_or_else(|| "MF NV12 Lock2D size overflow".to_string()),
                            OutputFormat::Iyuv => stride
                                .checked_mul(coded_h)
                                .and_then(|y| (stride / 2).checked_mul(coded_h).and_then(|uv| y.checked_add(uv)))
                                .ok_or_else(|| "MF IYUV Lock2D size overflow".to_string()),
                        };
                        match total_len {
                            Ok(total_len) => {
                                let slice = unsafe { std::slice::from_raw_parts(scanline0, total_len) };
                                match self.output_format {
                                    OutputFormat::Nv12 => {
                                        let uv_off = stride * coded_h;
                                        nv12_to_i420(
                                            &slice[..uv_off],
                                            stride,
                                            &slice[uv_off..],
                                            stride,
                                            vis_w,
                                            vis_h,
                                        )
                                    }
                                    OutputFormat::Iyuv => iyuv_to_i420(slice, stride, coded_h, vis_w, vis_h),
                                }
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        Err(format!("IMF2DBuffer::Lock2D returned invalid pitch={pitch}"))
                    };
                    let _ = unsafe { buf2d.Unlock2D() };
                    if result.is_ok() {
                        return result;
                    }
                }
            }

            // Path 3: Flat IMFMediaBuffer::Lock fallback.
            let mut ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            unsafe {
                media_buf
                    .Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(|e| format!("IMFMediaBuffer::Lock(out) failed: {e}"))?;
            }
            let stride = self.default_stride.max(self.coded_w).max(vis_w);
            let frame_res = if ptr.is_null() || cur_len == 0 {
                Err("IMFMediaBuffer::Lock(out) returned empty buffer".into())
            } else {
                let slice = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
                match self.output_format {
                    OutputFormat::Nv12 => {
                        let uv_off = stride * coded_h;
                        if slice.len() < uv_off {
                            Err(format!(
                                "MF NV12 buffer too short: {} < {uv_off}",
                                slice.len()
                            ))
                        } else {
                            nv12_to_i420(
                                &slice[..uv_off],
                                stride,
                                &slice[uv_off..],
                                stride,
                                vis_w,
                                vis_h,
                            )
                        }
                    }
                    OutputFormat::Iyuv => iyuv_to_i420(slice, stride, coded_h, vis_w, vis_h),
                }
            };
            let _ = unsafe { media_buf.Unlock() };
            frame_res
        }

        fn extract_d3d11_frame(&mut self, dxgi_buf: &IMFDXGIBuffer) -> Result<DecodedFrame, String> {
            let src_tex: ID3D11Texture2D = unsafe {
                let mut raw_tex: *mut std::ffi::c_void = std::ptr::null_mut();
                dxgi_buf
                    .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
                    .map_err(|e| format!("IMFDXGIBuffer::GetResource failed: {e}"))?;
                if raw_tex.is_null() {
                    return Err("IMFDXGIBuffer::GetResource returned null texture".into());
                }
                ID3D11Texture2D::from_raw(raw_tex)
            };
            let subresource = unsafe {
                dxgi_buf
                    .GetSubresourceIndex()
                    .map_err(|e| format!("IMFDXGIBuffer::GetSubresourceIndex failed: {e}"))?
            };

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };
            if src_desc.Format != DXGI_FORMAT_NV12 {
                return Err(format!(
                    "unexpected D3D11 decoder output format: {:?}",
                    src_desc.Format
                ));
            }

            let device = self
                .d3d_device
                .as_ref()
                .ok_or("D3D11 device missing")?;
            let context = self
                .d3d_context
                .as_ref()
                .ok_or("D3D11 context missing")?;

            let need_new_staging = match self.staging.as_ref() {
                Some(s) => {
                    s.width != src_desc.Width
                        || s.height != src_desc.Height
                        || s.format != src_desc.Format
                }
                None => true,
            };
            if need_new_staging {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: src_desc.Width,
                    Height: src_desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: src_desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging_tex = None;
                unsafe {
                    device
                        .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
                        .map_err(|e| format!("CreateTexture2D(staging) failed: {e}"))?;
                }
                let staging_tex = staging_tex.ok_or("CreateTexture2D returned null")?;
                self.staging = Some(StagingSurface {
                    tex: staging_tex,
                    width: src_desc.Width,
                    height: src_desc.Height,
                    format: src_desc.Format,
                });
            }

            let staging = self.staging.as_ref().unwrap();
            unsafe {
                context.CopySubresourceRegion(&staging.tex, 0, 0, 0, 0, &src_tex, subresource, None);
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                context
                    .Map(&staging.tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("D3D11 staging Map failed: {e}"))?;
            }

            let row_pitch = mapped.RowPitch as usize;
            let tex_h = src_desc.Height as usize;
            let vis_w = if self.visible_w > 0 && self.visible_w <= src_desc.Width as usize {
                self.visible_w
            } else {
                src_desc.Width as usize
            };
            let vis_h = if self.visible_h > 0 && self.visible_h <= tex_h {
                self.visible_h
            } else {
                tex_h
            };

            let res = if mapped.pData.is_null() {
                Err("D3D11 Map returned null pData".into())
            } else if let Some(total_bytes) = row_pitch.checked_mul(tex_h + tex_h / 2) {
                let data = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, total_bytes) };
                let uv_off = row_pitch * tex_h;
                nv12_to_i420(
                    &data[..uv_off],
                    row_pitch,
                    &data[uv_off..],
                    row_pitch,
                    vis_w,
                    vis_h,
                )
            } else {
                Err("D3D11 staging NV12 size overflow".into())
            };

            unsafe {
                context.Unmap(&staging.tex, 0);
            }
            res
        }
    }

    impl Drop for MfH264Decoder {
        fn drop(&mut self) {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                ManuallyDrop::drop(&mut self.mft);
            }
            // Drop all remaining COM interfaces before CoUninitialize so every Release()
            // executes while COM is still initialized on this thread.
            self.staging = None;
            self._dxgi_manager = None;
            self.d3d_context = None;
            self.d3d_device = None;
            if self.com_init_thread == Some(std::thread::current().id()) {
                unsafe { CoUninitialize() };
            }
        }
    }

    impl VideoDecoder for MfH264Decoder {
        fn name(&self) -> &'static str {
            if self.d3d11_active {
                "mf-h264 (D3D11 DXVA)"
            } else {
                "mf-h264 (SW MFT)"
            }
        }

        fn decode_annexb(&mut self, annexb: &[u8]) -> Result<Option<DecodedFrame>, String> {
            if annexb.is_empty() {
                return Ok(None);
            }

            let sample = self.build_input_sample(annexb)?;
            let mut latest: Option<DecodedFrame> = None;

            match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // Output queue full: drain before retrying input.
                    latest = self.drain_output()?;
                    unsafe {
                        self.mft
                            .ProcessInput(0, &sample, 0)
                            .map_err(|e2| format!("ProcessInput retry failed: {e2}"))?;
                    }
                }
                Err(e) => return Err(format!("ProcessInput failed: {e}")),
            }

            if let Some(frame) = self.drain_output()? {
                latest = Some(frame);
            }
            Ok(latest)
        }
    }
}

#[cfg(target_os = "windows")]
pub use win::MfH264Decoder;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_to_i420_crops_1088_coded_height_and_padded_stride() {
        let vis_w = 8;
        let vis_h = 4;
        let stride = 12; // 4 bytes padding per row
        let coded_h = 6; // 2 rows vertical padding
        let mut y_plane = vec![0u8; stride * coded_h];
        for row in 0..vis_h {
            for col in 0..vis_w {
                y_plane[row * stride + col] = (row * 10 + col) as u8;
            }
        }
        let mut uv_plane = vec![0u8; stride * (coded_h / 2)];
        for row in 0..(vis_h / 2) {
            for pair in 0..(vis_w / 2) {
                uv_plane[row * stride + pair * 2] = (100 + row * 10 + pair) as u8; // U
                uv_plane[row * stride + pair * 2 + 1] = (200 + row * 10 + pair) as u8; // V
            }
        }

        let frame = nv12_to_i420(&y_plane, stride, &uv_plane, stride, vis_w, vis_h)
            .expect("nv12_to_i420 should succeed");
        assert_eq!(frame.width, 8);
        assert_eq!(frame.height, 4);
        assert_eq!(frame.y.len(), 32);
        assert_eq!(frame.u.len(), 8);
        assert_eq!(frame.v.len(), 8);
        assert_eq!(frame.y[3 * 8 + 7], 37);
        assert_eq!(frame.u[1 * 4 + 3], 113);
        assert_eq!(frame.v[1 * 4 + 3], 213);
    }

    #[test]
    fn iyuv_to_i420_extracts_cropped_planes() {
        let stride = 8;
        let coded_h = 6;
        let vis_w = 6;
        let vis_h = 4;
        let y_bytes = stride * coded_h;
        let uv_bytes = (stride / 2) * (coded_h / 2);
        let mut buf = vec![0u8; y_bytes + uv_bytes * 2];
        buf[2 * stride + 5] = 77;
        buf[y_bytes + (stride / 2) + 2] = 88;
        buf[y_bytes + uv_bytes + (stride / 2) + 2] = 99;

        let frame = iyuv_to_i420(&buf, stride, coded_h, vis_w, vis_h).expect("iyuv_to_i420");
        assert_eq!(frame.width, 6);
        assert_eq!(frame.height, 4);
        assert_eq!(frame.y[2 * 6 + 5], 77);
        assert_eq!(frame.u[3 + 2], 88);
        assert_eq!(frame.v[3 + 2], 99);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn mf_h264_live_decode_color_and_resize_roundtrip() {
        use crate::decoder::VideoDecoder;
        use wlcast_proto::AtlasSlot;
        use wlcast_server::encoder::{OpenH264Encoder, VideoEncoder};

        let mut dec = MfH264Decoder::new().expect("MfH264Decoder::new on Windows");
        eprintln!("MF_DECODER_BACKEND={}", dec.name());

        // 1. Encode a 640x360 solid red frame with OpenH264 and decode with Media Foundation.
        let mut enc = OpenH264Encoder::new(640, 360, 60, 2_000_000).expect("openh264 enc");
        let red_360p = [220u8, 20, 20, 255].repeat(640 * 360);
        let mut decoded = None;
        for epoch in 1..=5u32 {
            let frames = enc.encode_rgba(&red_360p, 640, 360, epoch).expect("encode 360p");
            for f in frames {
                if let Some(d) = dec.decode_annexb(&f.annex_b).expect("mf decode 360p") {
                    decoded = Some(d);
                }
            }
            if decoded.is_some() {
                break;
            }
        }
        let d0 = decoded.expect("MF decoder produced no frame for 640x360 stream");
        assert_eq!(d0.width, 640);
        assert_eq!(d0.height, 360);
        let (r, g, b) = d0.sample_rect_avg_rgb(&AtlasSlot {
            win_id: 1,
            x: 100,
            y: 100,
            w: 100,
            h: 100,
        });
        assert!(
            r > 180 && g < 60 && b < 60,
            "expected red decoded pixel, got RGB=({r},{g},{b})"
        );

        // 2. Mid-stream resolution change to 320x240 solid blue (tests MF_E_TRANSFORM_STREAM_CHANGE).
        let blue_240p = [20u8, 30, 220, 255].repeat(320 * 240);
        let mut decoded2 = None;
        for epoch in 6..=10u32 {
            let frames = enc.encode_rgba(&blue_240p, 320, 240, epoch).expect("encode 240p");
            for f in frames {
                if let Some(d) = dec.decode_annexb(&f.annex_b).expect("mf decode 240p") {
                    if d.width == 320 && d.height == 240 {
                        decoded2 = Some(d);
                    }
                }
            }
            if decoded2.is_some() {
                break;
            }
        }
        let d1 = decoded2.expect("MF decoder did not resize to 320x240");
        let (r2, g2, b2) = d1.sample_rect_avg_rgb(&AtlasSlot {
            win_id: 1,
            x: 40,
            y: 40,
            w: 80,
            h: 80,
        });
        assert!(
            b2 > 180 && r2 < 60 && g2 < 70,
            "expected blue decoded pixel after resize, got RGB=({r2},{g2},{b2})"
        );

        eprintln!(
            "MF_DECODER_LIVE_OK: backend={} 640x360_rgb=({r},{g},{b}) 320x240_rgb=({r2},{g2},{b2})",
            dec.name()
        );
    }
}
