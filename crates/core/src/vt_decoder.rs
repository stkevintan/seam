//! Native macOS VideoToolbox H.264 hardware decoder (`vt-h264`).
//!
//! Uses Apple's VideoToolbox, CoreMedia, CoreVideo, and CoreFoundation C APIs
//! directly via FFI (zero extra crates). Decodes Annex-B H.264 Access Units
//! synchronously with `kVTDecompressionPropertyKey_RealTime = true`, supports
//! mid-stream SPS/PPS resolution changes by recreating the decompression session,
//! and outputs owned I420 `DecodedFrame`s compatible with `WgpuRenderer` and
//! `SoftbufferRenderer`.

use crate::decoder::DecodedFrame;

/// Parsed H.264 Annex-B Access Unit converted into length-prefixed AVCC VCL bytes
/// plus any extracted SPS / PPS parameter sets (without start codes).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ParsedAccessUnit {
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub avcc: Vec<u8>,
    pub has_vcl: bool,
    pub is_idr: bool,
}

/// Split an Annex-B H.264 byte stream into parameter sets (SPS/PPS) and a 4-byte
/// big-endian length-prefixed AVCC payload containing VCL slices (NAL types 1..=5).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_annexb_to_avcc(annexb: &[u8]) -> ParsedAccessUnit {
    let mut out = ParsedAccessUnit::default();
    let len = annexb.len();
    let mut i = 0usize;

    // Collect start-code-delimited NALU ranges: (nalu_start, nalu_end)
    let mut nalus: Vec<(usize, usize)> = Vec::new();
    let mut cur_start: Option<usize> = None;

    while i < len {
        let sc_len = if i + 3 < len
            && annexb[i] == 0
            && annexb[i + 1] == 0
            && annexb[i + 2] == 0
            && annexb[i + 3] == 1
        {
            4
        } else if i + 2 < len && annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
            3
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(s) = cur_start {
                if s < i {
                    nalus.push((s, i));
                }
            }
            i += sc_len;
            cur_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = cur_start {
        if s < len {
            nalus.push((s, len));
        }
    }

    for (s, e) in nalus {
        let nalu = &annexb[s..e];
        if nalu.is_empty() {
            continue;
        }
        let nal_type = nalu[0] & 0x1F;
        match nal_type {
            7 => out.sps = Some(nalu.to_vec()),
            8 => out.pps = Some(nalu.to_vec()),
            1..=5 => {
                if nalu.len() <= u32::MAX as usize {
                    out.avcc.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
                    out.avcc.extend_from_slice(nalu);
                    out.has_vcl = true;
                    if nal_type == 5 {
                        out.is_idr = true;
                    }
                }
            }
            // Skip AUD (9), SEI (6), filler (12), etc. for AVCC sample buffer
            _ => {}
        }
    }

    out
}

/// Convert two-plane NV12 (`420v`/`420f`) pixel buffer planes into an owned I420 `DecodedFrame`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn nv12_planes_to_i420(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
) -> Option<DecodedFrame> {
    let w = width & !1;
    let h = height & !1;
    if w < 2 || h < 2 || y_stride < w || uv_stride < w {
        return None;
    }
    let half_w = w / 2;
    let half_h = h / 2;
    let needed_y = y_stride.checked_mul(h - 1)?.checked_add(w)?;
    let needed_uv = uv_stride.checked_mul(half_h - 1)?.checked_add(w)?;
    if y_plane.len() < needed_y || uv_plane.len() < needed_uv {
        return None;
    }

    let mut y = Vec::with_capacity(w * h);
    for row in 0..h {
        let off = row * y_stride;
        y.extend_from_slice(&y_plane[off..off + w]);
    }

    let mut u = Vec::with_capacity(half_w * half_h);
    let mut v = Vec::with_capacity(half_w * half_h);
    for row in 0..half_h {
        let off = row * uv_stride;
        let uv_row = &uv_plane[off..off + w];
        for pair in uv_row.chunks_exact(2) {
            u.push(pair[0]);
            v.push(pair[1]);
        }
    }

    Some(DecodedFrame {
        width: w,
        height: h,
        y,
        u,
        v,
    })
}

/// Convert three-plane I420 (`y420`/`f420`) pixel buffer planes into an owned I420 `DecodedFrame`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn i420_planes_to_frame(
    y_plane: &[u8],
    y_stride: usize,
    u_plane: &[u8],
    u_stride: usize,
    v_plane: &[u8],
    v_stride: usize,
    width: usize,
    height: usize,
) -> Option<DecodedFrame> {
    let w = width & !1;
    let h = height & !1;
    let half_w = w / 2;
    let half_h = h / 2;
    if w < 2 || h < 2 || y_stride < w || u_stride < half_w || v_stride < half_w {
        return None;
    }
    let needed_y = y_stride.checked_mul(h - 1)?.checked_add(w)?;
    let needed_u = u_stride.checked_mul(half_h - 1)?.checked_add(half_w)?;
    let needed_v = v_stride.checked_mul(half_h - 1)?.checked_add(half_w)?;
    if y_plane.len() < needed_y || u_plane.len() < needed_u || v_plane.len() < needed_v {
        return None;
    }

    let mut y = Vec::with_capacity(w * h);
    for row in 0..h {
        let off = row * y_stride;
        y.extend_from_slice(&y_plane[off..off + w]);
    }

    let mut u = Vec::with_capacity(half_w * half_h);
    for row in 0..half_h {
        let off = row * u_stride;
        u.extend_from_slice(&u_plane[off..off + half_w]);
    }

    let mut v = Vec::with_capacity(half_w * half_h);
    for row in 0..half_h {
        let off = row * v_stride;
        v.extend_from_slice(&v_plane[off..off + half_w]);
    }

    Some(DecodedFrame {
        width: w,
        height: h,
        y,
        u,
        v,
    })
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;
    use crate::decoder::VideoDecoder;
    use std::ffi::c_void;
    use std::ptr;

    type OSStatus = i32;
    type CFIndex = isize;
    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFStringRef = *const c_void;
    type CMFormatDescriptionRef = *const c_void;
    type CMBlockBufferRef = *mut c_void;
    type CMSampleBufferRef = *mut c_void;
    type CVPixelBufferRef = *mut c_void;
    type CVImageBufferRef = *mut c_void;
    type VTDecompressionSessionRef = *mut c_void;

    const K_CF_NUMBER_SINT32_TYPE: CFIndex = 3;
    const K_CM_BLOCK_BUFFER_ASSURE_MEMORY_NOW_FLAG: u32 = 1 << 0;
    const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;

    const K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE: u32 = 0x3432_3076; // '420v' (NV12)
    const K_CV_PIXEL_FORMAT_420_BIPLANAR_FULL_RANGE: u32 = 0x3432_3066; // '420f' (NV12)
    const K_CV_PIXEL_FORMAT_420_PLANAR: u32 = 0x7934_3230; // 'y420' (I420)
    const K_CV_PIXEL_FORMAT_420_PLANAR_FULL_RANGE: u32 = 0x6634_3230; // 'f420' (I420)

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }

    type VTDecompressionOutputCallback = unsafe extern "C" fn(
        decompression_output_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: OSStatus,
        info_flags: u32,
        image_buffer: CVImageBufferRef,
        presentation_time_stamp: CMTime,
        presentation_duration: CMTime,
    );

    #[repr(C)]
    struct VTDecompressionOutputCallbackRecord {
        decompression_output_callback: Option<VTDecompressionOutputCallback>,
        decompression_output_ref_con: *mut c_void,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;

        fn CFRelease(cf: CFTypeRef);
        fn CFNumberCreate(
            allocator: CFAllocatorRef,
            the_type: CFIndex,
            value_ptr: *const c_void,
        ) -> CFNumberRef;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: CFIndex,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
    }

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        static kCVPixelBufferPixelFormatTypeKey: CFStringRef;

        fn CVPixelBufferLockBaseAddress(
            pixel_buffer: CVPixelBufferRef,
            lock_flags: u64,
        ) -> i32;
        fn CVPixelBufferUnlockBaseAddress(
            pixel_buffer: CVPixelBufferRef,
            unlock_flags: u64,
        ) -> i32;
        fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
        fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
        fn CVPixelBufferGetPixelFormatType(pixel_buffer: CVPixelBufferRef) -> u32;
        fn CVPixelBufferIsPlanar(pixel_buffer: CVPixelBufferRef) -> u8;
        fn CVPixelBufferGetPlaneCount(pixel_buffer: CVPixelBufferRef) -> usize;
        fn CVPixelBufferGetBaseAddressOfPlane(
            pixel_buffer: CVPixelBufferRef,
            plane_index: usize,
        ) -> *mut c_void;
        fn CVPixelBufferGetBytesPerRowOfPlane(
            pixel_buffer: CVPixelBufferRef,
            plane_index: usize,
        ) -> usize;
        fn CVPixelBufferGetHeightOfPlane(
            pixel_buffer: CVPixelBufferRef,
            plane_index: usize,
        ) -> usize;
    }

    #[link(name = "CoreMedia", kind = "framework")]
    unsafe extern "C" {
        fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
            allocator: CFAllocatorRef,
            parameter_set_count: usize,
            parameter_set_pointers: *const *const u8,
            parameter_set_sizes: *const usize,
            nal_unit_header_length: i32,
            format_description_out: *mut CMFormatDescriptionRef,
        ) -> OSStatus;

        fn CMBlockBufferCreateWithMemoryBlock(
            structure_allocator: CFAllocatorRef,
            memory_block: *mut c_void,
            block_length: usize,
            block_allocator: CFAllocatorRef,
            custom_block_source: *const c_void,
            offset_to_data: usize,
            data_length: usize,
            flags: u32,
            block_buffer_out: *mut CMBlockBufferRef,
        ) -> OSStatus;

        fn CMBlockBufferReplaceDataBytes(
            source_bytes: *const c_void,
            destination_buffer: CMBlockBufferRef,
            offset_into_destination: usize,
            data_length: usize,
        ) -> OSStatus;

        fn CMSampleBufferCreateReady(
            allocator: CFAllocatorRef,
            data_buffer: CMBlockBufferRef,
            format_description: CMFormatDescriptionRef,
            num_samples: CFIndex,
            num_sample_timing_entries: CFIndex,
            sample_timing_array: *const c_void,
            num_sample_size_entries: CFIndex,
            sample_size_array: *const usize,
            sample_buffer_out: *mut CMSampleBufferRef,
        ) -> OSStatus;
    }

    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        static kVTDecompressionPropertyKey_RealTime: CFStringRef;

        fn VTDecompressionSessionCreate(
            allocator: CFAllocatorRef,
            video_format_description: CMFormatDescriptionRef,
            video_decoder_specification: CFDictionaryRef,
            destination_image_buffer_attributes: CFDictionaryRef,
            output_callback: *const VTDecompressionOutputCallbackRecord,
            decompression_session_out: *mut VTDecompressionSessionRef,
        ) -> OSStatus;

        fn VTDecompressionSessionDecodeFrame(
            session: VTDecompressionSessionRef,
            sample_buffer: CMSampleBufferRef,
            decode_flags: u32,
            source_frame_ref_con: *mut c_void,
            info_flags_out: *mut u32,
        ) -> OSStatus;

        fn VTDecompressionSessionWaitForAsynchronousFrames(
            session: VTDecompressionSessionRef,
        ) -> OSStatus;

        fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);

        fn VTSessionSetProperty(
            session: *mut c_void,
            property_key: CFStringRef,
            property_value: CFTypeRef,
        ) -> OSStatus;
    }

    /// RAII guard for releasing CoreFoundation / CoreMedia objects on drop.
    struct CfGuard(CFTypeRef);
    impl Drop for CfGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    struct CallbackSlot {
        result: Option<Result<DecodedFrame, String>>,
    }

    unsafe extern "C" fn vt_output_callback(
        decompression_output_ref_con: *mut c_void,
        _source_frame_ref_con: *mut c_void,
        status: OSStatus,
        _info_flags: u32,
        image_buffer: CVImageBufferRef,
        _pts: CMTime,
        _duration: CMTime,
    ) {
        if decompression_output_ref_con.is_null() {
            return;
        }
        let slot = unsafe { &mut *(decompression_output_ref_con as *mut CallbackSlot) };
        if status != 0 {
            slot.result = Some(Err(format!("VideoToolbox decode callback OSStatus={status}")));
            return;
        }
        if image_buffer.is_null() {
            return;
        }
        slot.result = Some(unsafe { extract_cv_pixel_buffer(image_buffer) });
    }

    unsafe fn extract_cv_pixel_buffer(pixel_buf: CVPixelBufferRef) -> Result<DecodedFrame, String> {
        let lock_rc = unsafe {
            CVPixelBufferLockBaseAddress(pixel_buf, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY)
        };
        if lock_rc != 0 {
            return Err(format!("CVPixelBufferLockBaseAddress failed: {lock_rc}"));
        }

        let res = (|| -> Result<DecodedFrame, String> {
            let width = unsafe { CVPixelBufferGetWidth(pixel_buf) };
            let height = unsafe { CVPixelBufferGetHeight(pixel_buf) };
            let fmt = unsafe { CVPixelBufferGetPixelFormatType(pixel_buf) };
            let planar = unsafe { CVPixelBufferIsPlanar(pixel_buf) } != 0;
            let planes = unsafe { CVPixelBufferGetPlaneCount(pixel_buf) };

            if !planar {
                return Err(format!("unexpected non-planar CVPixelBuffer fmt=0x{fmt:08x}"));
            }

            match fmt {
                K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE
                | K_CV_PIXEL_FORMAT_420_BIPLANAR_FULL_RANGE
                    if planes >= 2 =>
                {
                    let y_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(pixel_buf, 0) } as *const u8;
                    let y_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(pixel_buf, 0) };
                    let y_h = unsafe { CVPixelBufferGetHeightOfPlane(pixel_buf, 0) };
                    let uv_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(pixel_buf, 1) } as *const u8;
                    let uv_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(pixel_buf, 1) };
                    let uv_h = unsafe { CVPixelBufferGetHeightOfPlane(pixel_buf, 1) };
                    if y_ptr.is_null() || uv_ptr.is_null() {
                        return Err("CVPixelBuffer returned null plane pointer".into());
                    }
                    let y_len = y_stride.checked_mul(y_h).ok_or("Y plane size overflow")?;
                    let uv_len = uv_stride.checked_mul(uv_h).ok_or("UV plane size overflow")?;
                    let y_slice = unsafe { std::slice::from_raw_parts(y_ptr, y_len) };
                    let uv_slice = unsafe { std::slice::from_raw_parts(uv_ptr, uv_len) };
                    nv12_planes_to_i420(y_slice, y_stride, uv_slice, uv_stride, width, height)
                        .ok_or_else(|| {
                            format!(
                                "invalid NV12 CVPixelBuffer geometry {}x{} strides=({},{})",
                                width, height, y_stride, uv_stride
                            )
                        })
                }
                K_CV_PIXEL_FORMAT_420_PLANAR | K_CV_PIXEL_FORMAT_420_PLANAR_FULL_RANGE
                    if planes >= 3 =>
                {
                    let y_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(pixel_buf, 0) } as *const u8;
                    let y_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(pixel_buf, 0) };
                    let y_h = unsafe { CVPixelBufferGetHeightOfPlane(pixel_buf, 0) };
                    let u_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(pixel_buf, 1) } as *const u8;
                    let u_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(pixel_buf, 1) };
                    let u_h = unsafe { CVPixelBufferGetHeightOfPlane(pixel_buf, 1) };
                    let v_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(pixel_buf, 2) } as *const u8;
                    let v_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(pixel_buf, 2) };
                    let v_h = unsafe { CVPixelBufferGetHeightOfPlane(pixel_buf, 2) };
                    if y_ptr.is_null() || u_ptr.is_null() || v_ptr.is_null() {
                        return Err("CVPixelBuffer returned null planar pointer".into());
                    }
                    let y_len = y_stride.checked_mul(y_h).ok_or("Y plane size overflow")?;
                    let u_len = u_stride.checked_mul(u_h).ok_or("U plane size overflow")?;
                    let v_len = v_stride.checked_mul(v_h).ok_or("V plane size overflow")?;
                    let y_slice = unsafe { std::slice::from_raw_parts(y_ptr, y_len) };
                    let u_slice = unsafe { std::slice::from_raw_parts(u_ptr, u_len) };
                    let v_slice = unsafe { std::slice::from_raw_parts(v_ptr, v_len) };
                    i420_planes_to_frame(
                        y_slice, y_stride, u_slice, u_stride, v_slice, v_stride, width, height,
                    )
                    .ok_or_else(|| {
                        format!(
                            "invalid I420 CVPixelBuffer geometry {}x{} strides=({},{},{})",
                            width, height, y_stride, u_stride, v_stride
                        )
                    })
                }
                _ => Err(format!(
                    "unsupported CVPixelBuffer format 0x{fmt:08x} (planes={planes})"
                )),
            }
        })();

        unsafe { CVPixelBufferUnlockBaseAddress(pixel_buf, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
        res
    }

    pub struct VtH264Decoder {
        sps: Option<Vec<u8>>,
        pps: Option<Vec<u8>>,
        format_desc: CMFormatDescriptionRef,
        session: VTDecompressionSessionRef,
        // Heap-allocated callback slot passed as `decompression_output_ref_con` so its address
        // stays valid across moves of `VtH264Decoder` and across deferred VideoToolbox DPB
        // flushes (e.g. during `teardown_session()`). Reclaimed in `Drop` only after the session
        // has been waited on and invalidated.
        output_slot: *mut CallbackSlot,
    }

    // All VideoToolbox session calls are serialized by `&mut self` on the decoder thread.
    unsafe impl Send for VtH264Decoder {}

    impl VtH264Decoder {
        pub fn new() -> Result<Self, String> {
            let output_slot = Box::into_raw(Box::new(CallbackSlot { result: None }));
            Ok(Self {
                sps: None,
                pps: None,
                format_desc: ptr::null(),
                session: ptr::null_mut(),
                output_slot,
            })
        }

        fn teardown_session(&mut self) {
            if !self.session.is_null() {
                unsafe {
                    let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
                    VTDecompressionSessionInvalidate(self.session);
                    CFRelease(self.session as CFTypeRef);
                }
                self.session = ptr::null_mut();
            }
            if !self.format_desc.is_null() {
                unsafe { CFRelease(self.format_desc) };
                self.format_desc = ptr::null();
            }
            // Discard any frame flushed while waiting on the torn-down session.
            unsafe {
                (*self.output_slot).result = None;
            }
        }

        fn ensure_session(&mut self) -> Result<(), String> {
            if !self.session.is_null() && !self.format_desc.is_null() {
                return Ok(());
            }
            let (Some(sps), Some(pps)) = (self.sps.as_deref(), self.pps.as_deref()) else {
                return Ok(());
            };

            let ptrs = [sps.as_ptr(), pps.as_ptr()];
            let sizes = [sps.len(), pps.len()];
            let mut fmt_desc: CMFormatDescriptionRef = ptr::null();
            let status = unsafe {
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    ptr::null(),
                    2,
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &mut fmt_desc,
                )
            };
            if status != 0 || fmt_desc.is_null() {
                return Err(format!(
                    "CMVideoFormatDescriptionCreateFromH264ParameterSets failed: OSStatus={status}"
                ));
            }
            let fmt_guard = CfGuard(fmt_desc);

            let pix_fmt = K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE as i32;
            let cf_fmt = unsafe {
                CFNumberCreate(
                    ptr::null(),
                    K_CF_NUMBER_SINT32_TYPE,
                    &pix_fmt as *const i32 as *const c_void,
                )
            };
            if cf_fmt.is_null() {
                return Err("CFNumberCreate failed for NV12 pixel format".into());
            }
            let _fmt_num_guard = CfGuard(cf_fmt);

            let keys = [unsafe { kCVPixelBufferPixelFormatTypeKey } as *const c_void];
            let vals = [cf_fmt as *const c_void];
            let dst_attrs = unsafe {
                CFDictionaryCreate(
                    ptr::null(),
                    keys.as_ptr(),
                    vals.as_ptr(),
                    1,
                    (&raw const kCFTypeDictionaryKeyCallBacks) as *const c_void,
                    (&raw const kCFTypeDictionaryValueCallBacks) as *const c_void,
                )
            };
            if dst_attrs.is_null() {
                return Err("CFDictionaryCreate failed for destination attributes".into());
            }
            let _dst_attrs_guard = CfGuard(dst_attrs);

            let cb_record = VTDecompressionOutputCallbackRecord {
                decompression_output_callback: Some(vt_output_callback),
                decompression_output_ref_con: self.output_slot as *mut c_void,
            };

            let mut session: VTDecompressionSessionRef = ptr::null_mut();
            let status = unsafe {
                VTDecompressionSessionCreate(
                    ptr::null(),
                    fmt_desc,
                    ptr::null(),
                    dst_attrs,
                    &cb_record,
                    &mut session,
                )
            };
            if status != 0 || session.is_null() {
                return Err(format!(
                    "VTDecompressionSessionCreate failed: OSStatus={status}"
                ));
            }

            unsafe {
                let _ = VTSessionSetProperty(
                    session,
                    kVTDecompressionPropertyKey_RealTime,
                    kCFBooleanTrue,
                );
            }

            // Transfer ownership out of fmt_guard into self.
            std::mem::forget(fmt_guard);
            self.format_desc = fmt_desc;
            self.session = session;
            tracing::info!("vt-h264 VideoToolbox decompression session ready");
            Ok(())
        }
    }

    impl Drop for VtH264Decoder {
        fn drop(&mut self) {
            // Wait for and invalidate any active VideoToolbox session before freeing `output_slot`
            // so `vt_output_callback` can never fire against freed memory.
            self.teardown_session();
            if !self.output_slot.is_null() {
                unsafe {
                    drop(Box::from_raw(self.output_slot));
                }
                self.output_slot = ptr::null_mut();
            }
        }
    }

    impl VideoDecoder for VtH264Decoder {
        fn name(&self) -> &'static str {
            "vt-h264 (VideoToolbox)"
        }

        fn decode_annexb(&mut self, annexb: &[u8]) -> Result<Option<DecodedFrame>, String> {
            let parsed = parse_annexb_to_avcc(annexb);

            let mut params_changed = false;
            if let Some(sps) = parsed.sps {
                if self.sps.as_deref() != Some(sps.as_slice()) {
                    self.sps = Some(sps);
                    params_changed = true;
                }
            }
            if let Some(pps) = parsed.pps {
                if self.pps.as_deref() != Some(pps.as_slice()) {
                    self.pps = Some(pps);
                    params_changed = true;
                }
            }

            if params_changed {
                self.teardown_session();
            }

            if !parsed.has_vcl || parsed.avcc.is_empty() {
                return Ok(None);
            }

            self.ensure_session()?;
            if self.session.is_null() || self.format_desc.is_null() {
                // Waiting for initial SPS/PPS keyframe.
                return Ok(None);
            }

            let mut block_buf: CMBlockBufferRef = ptr::null_mut();
            let status = unsafe {
                CMBlockBufferCreateWithMemoryBlock(
                    ptr::null(),
                    ptr::null_mut(),
                    parsed.avcc.len(),
                    ptr::null(),
                    ptr::null(),
                    0,
                    parsed.avcc.len(),
                    K_CM_BLOCK_BUFFER_ASSURE_MEMORY_NOW_FLAG,
                    &mut block_buf,
                )
            };
            if status != 0 || block_buf.is_null() {
                return Err(format!(
                    "CMBlockBufferCreateWithMemoryBlock failed: OSStatus={status}"
                ));
            }
            let _block_guard = CfGuard(block_buf as CFTypeRef);

            let status = unsafe {
                CMBlockBufferReplaceDataBytes(
                    parsed.avcc.as_ptr() as *const c_void,
                    block_buf,
                    0,
                    parsed.avcc.len(),
                )
            };
            if status != 0 {
                return Err(format!(
                    "CMBlockBufferReplaceDataBytes failed: OSStatus={status}"
                ));
            }

            let sample_size = parsed.avcc.len();
            let mut sample_buf: CMSampleBufferRef = ptr::null_mut();
            let status = unsafe {
                CMSampleBufferCreateReady(
                    ptr::null(),
                    block_buf,
                    self.format_desc,
                    1,
                    0,
                    ptr::null(),
                    1,
                    &sample_size,
                    &mut sample_buf,
                )
            };
            if status != 0 || sample_buf.is_null() {
                return Err(format!("CMSampleBufferCreateReady failed: OSStatus={status}"));
            }
            let _sample_guard = CfGuard(sample_buf as CFTypeRef);

            unsafe {
                (*self.output_slot).result = None;
            }
            let mut info_flags: u32 = 0;
            let status = unsafe {
                VTDecompressionSessionDecodeFrame(
                    self.session,
                    sample_buf,
                    0, // Synchronous decode (no async worker-thread dispatch).
                    ptr::null_mut(),
                    &mut info_flags,
                )
            };
            if status != 0 {
                unsafe {
                    (*self.output_slot).result = None;
                }
                // kVTInvalidSessionErr (-12903) occurs after macOS sleep/wake or GPU switch:
                // tear down so the next frame recreates the session cleanly.
                if status == -12903 {
                    self.teardown_session();
                }
                return Err(format!(
                    "VTDecompressionSessionDecodeFrame failed: OSStatus={status}"
                ));
            }

            let result = unsafe { (*self.output_slot).result.take() };
            match result {
                Some(Ok(frame)) => Ok(Some(frame)),
                Some(Err(e)) => Err(e),
                None => Ok(None),
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_impl::VtH264Decoder;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_annexb_extracts_sps_pps_and_length_prefixed_vcl() {
        let mut stream = Vec::new();
        // 4-byte start code + SPS (type 7)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E]);
        // 3-byte start code + PPS (type 8)
        stream.extend_from_slice(&[0, 0, 1, 0x68, 0xCE, 0x3C]);
        // SEI (type 6) — should be skipped from AVCC
        stream.extend_from_slice(&[0, 0, 0, 1, 0x06, 0x05, 0x01, 0xAA]);
        // IDR slice (type 5)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xFF]);

        let parsed = parse_annexb_to_avcc(&stream);
        assert_eq!(parsed.sps.as_deref(), Some(&[0x67, 0x42, 0x00, 0x1E][..]));
        assert_eq!(parsed.pps.as_deref(), Some(&[0x68, 0xCE, 0x3C][..]));
        assert!(parsed.has_vcl);
        assert!(parsed.is_idr);
        assert_eq!(
            parsed.avcc,
            vec![0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0xFF]
        );
    }

    #[test]
    fn nv12_planes_to_i420_handles_padded_strides() {
        let y_stride = 8;
        let uv_stride = 8;
        let mut y_plane = vec![0u8; y_stride * 4];
        for row in 0..4 {
            for col in 0..4 {
                y_plane[row * y_stride + col] = (row * 10 + col) as u8;
            }
        }
        let mut uv_plane = vec![0u8; uv_stride * 2];
        for row in 0..2 {
            uv_plane[row * uv_stride] = 100 + row as u8; // U0
            uv_plane[row * uv_stride + 1] = 200 + row as u8; // V0
            uv_plane[row * uv_stride + 2] = 110 + row as u8; // U1
            uv_plane[row * uv_stride + 3] = 210 + row as u8; // V1
        }
        let frame = nv12_planes_to_i420(&y_plane, y_stride, &uv_plane, uv_stride, 4, 4)
            .expect("valid NV12");
        assert_eq!((frame.width, frame.height), (4, 4));
        assert_eq!(frame.y.len(), 16);
        assert_eq!(frame.y[0..4], [0, 1, 2, 3]);
        assert_eq!(frame.y[4..8], [10, 11, 12, 13]);
        assert_eq!(frame.u, vec![100, 110, 101, 111]);
        assert_eq!(frame.v, vec![200, 210, 201, 211]);
    }

    #[test]
    fn i420_planes_to_frame_handles_padded_strides() {
        let y = vec![1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99];
        let u = vec![10, 11, 88];
        let v = vec![20, 21, 77];
        let frame = i420_planes_to_frame(&y, 6, &u, 3, &v, 3, 4, 2).expect("valid I420");
        assert_eq!((frame.width, frame.height), (4, 2));
        assert_eq!(frame.y, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(frame.u, vec![10, 11]);
        assert_eq!(frame.v, vec![20, 21]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vt_h264_live_decode_color_and_resize_roundtrip() {
        use crate::decoder::VideoDecoder;
        use wlcast_proto::AtlasSlot;
        use wlcast_server::encoder::{OpenH264Encoder, VideoEncoder};

        let mut dec = VtH264Decoder::new().expect("VtH264Decoder::new failed");

        // Phase 1: 640x360 solid red
        let mut enc = OpenH264Encoder::new(640, 360, 60, 2_000_000).expect("openh264 enc");
        let red_rgba = [220u8, 20, 20, 255].repeat(640 * 360);
        let mut decoded1 = None;
        for epoch in 1..=5u32 {
            let frames = enc
                .encode_rgba(&red_rgba, 640, 360, epoch)
                .expect("encode red");
            for f in frames {
                if let Some(d) = dec.decode_annexb(&f.annex_b).expect("vt decode red") {
                    decoded1 = Some(d);
                }
            }
            if decoded1.is_some() {
                break;
            }
        }
        let f1 = decoded1.expect("expected decoded 640x360 frame from VideoToolbox");
        assert_eq!((f1.width, f1.height), (640, 360));
        let (r1, g1, b1) = f1.sample_rect_avg_rgb(&AtlasSlot {
            win_id: 1,
            x: 16,
            y: 16,
            w: 600,
            h: 320,
        });
        assert!(
            r1 > 170 && g1 < 70 && b1 < 70,
            "expected red frame from VideoToolbox, got ({r1},{g1},{b1})"
        );

        // Phase 2: mid-stream resize to 320x240 solid blue
        let blue_rgba = [20u8, 20, 220, 255].repeat(320 * 240);
        let mut decoded2 = None;
        for epoch in 6..=10u32 {
            let frames = enc
                .encode_rgba(&blue_rgba, 320, 240, epoch)
                .expect("encode blue");
            for f in frames {
                if let Some(d) = dec.decode_annexb(&f.annex_b).expect("vt decode blue") {
                    if (d.width, d.height) == (320, 240) {
                        decoded2 = Some(d);
                    }
                }
            }
            if decoded2.is_some() {
                break;
            }
        }
        let f2 = decoded2.expect("expected resized 320x240 frame from VideoToolbox");
        assert_eq!((f2.width, f2.height), (320, 240));
        let (r2, g2, b2) = f2.sample_rect_avg_rgb(&AtlasSlot {
            win_id: 1,
            x: 16,
            y: 16,
            w: 280,
            h: 200,
        });
        assert!(
            r2 < 70 && g2 < 70 && b2 > 170,
            "expected blue resized frame from VideoToolbox, got ({r2},{g2},{b2})"
        );
        println!(
            "VT_DECODER_LIVE_OK: backend={} 640x360_rgb=({},{},{}) 320x240_rgb=({},{},{})",
            dec.name(),
            r1,
            g1,
            b1,
            r2,
            g2,
            b2
        );
    }
}
