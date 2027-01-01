use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use wlcast_ffi::{
    FfiAudioOutputMode, FfiConnectConfig, FfiDecodedFrame, FfiDisplayInfo, FfiLayoutSnapshot,
    FfiSessionEffect, FfiVideoOutputMode, WlcastClient, WlcastEventHandler,
};
use wlcast_proto::{
    AtlasSlot, ChromaFormat, VideoCodec, WindowKind, WindowMeta, build_epoch_sei_nalu, S2C,
};
use wlcast_transport::iroh_backend::{IrohRelayConfig, IrohServerConfig, spawn_iroh_server};
use wlcast_transport::{ServerTransport, ServerTransportEvent};

#[derive(Default)]
struct CaptureState {
    connected: bool,
    window_created: bool,
    layout_changed: bool,
    encoded_frames: usize,
    matched_layout_on_video: bool,
    last_annexb_len: usize,
}

struct TestHandler {
    inner: Arc<(Mutex<CaptureState>, Condvar)>,
}

impl WlcastEventHandler for TestHandler {
    fn on_connected(&self) {
        let (lock, cv) = &*self.inner;
        lock.lock().unwrap().connected = true;
        cv.notify_all();
    }

    fn on_disconnected(&self) {}

    fn on_effect(&self, effect: FfiSessionEffect) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap();
        match effect {
            FfiSessionEffect::WindowCreated { .. } => st.window_created = true,
            FfiSessionEffect::LayoutChanged { .. } => st.layout_changed = true,
            _ => {}
        }
        cv.notify_all();
    }

    fn on_encoded_video(
        &self,
        epoch: Option<u32>,
        layout: Option<FfiLayoutSnapshot>,
        annexb: Vec<u8>,
    ) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap();
        st.encoded_frames += 1;
        st.last_annexb_len = annexb.len();
        if epoch == Some(1) {
            if let Some(l) = layout {
                if !l.slots.is_empty() {
                    st.matched_layout_on_video = true;
                }
            }
        }
        cv.notify_all();
    }

    fn on_decoded_frame(
        &self,
        _epoch: Option<u32>,
        _layout: Option<FfiLayoutSnapshot>,
        _frame: FfiDecodedFrame,
    ) {
    }

    fn on_audio_pcmu(&self, _pcmu: Vec<u8>) {}
}

#[test]
fn ffi_client_streams_encoded_annexb_over_iroh_and_tracks_session_state() {
    let stop = Arc::new(AtomicBool::new(false));
    let server = spawn_iroh_server(
        IrohServerConfig {
            relay: IrohRelayConfig::Disabled,
            key_path: None,
            auth_token: Some("ffi-test-token".to_string()),
        },
        stop,
        move |mut transport| {
            transport.send_control(
                &S2C::ServerHello {
                    session_id: 42,
                    video_codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    supports_audio: false,
                },
                false,
            );
            transport.send_control(
                &S2C::WindowCreate(WindowMeta {
                    win_id: 1,
                    kind: WindowKind::Toplevel,
                    parent_id: None,
                    rel_x: 0,
                    rel_y: 0,
                    w: 640,
                    h: 480,
                    scale: 1.0,
                    title: "FFI Test Window".to_string(),
                    app_id: "org.wlcast.test".to_string(),
                    accept_focus: true,
                    input_region: None,
                    decorated: true,
                }),
                false,
            );
            transport.send_control(
                &S2C::AtlasLayout {
                    epoch: 1,
                    atlas_w: 1024,
                    atlas_h: 768,
                    slots: vec![AtlasSlot {
                        win_id: 1,
                        x: 0,
                        y: 0,
                        w: 640,
                        h: 480,
                    }],
                },
                false,
            );

            // Build a synthetic Annex-B access unit with epoch=1 SEI NALU + dummy SPS/IDR bytes.
            let mut au = build_epoch_sei_nalu(1);
            au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0, 0, 0, 1, 0x65, 0x88]);
            let _ = transport.send_video_au(au.clone());

            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                for ev in transport.poll_events(Duration::from_millis(50)) {
                    match ev {
                        ServerTransportEvent::RequestKeyframe => {
                            let _ = transport.send_video_au(au.clone());
                        }
                        ServerTransportEvent::Disconnected => return,
                        _ => {}
                    }
                }
            }
        },
    )
    .expect("spawn_iroh_server");

    let shared = Arc::new((Mutex::new(CaptureState::default()), Condvar::new()));
    let handler = Box::new(TestHandler {
        inner: shared.clone(),
    });

    let cfg = FfiConnectConfig {
        server_addr: server.ticket.clone(),
        local_ip: None,
        auth_token: None,
        tls: None,
        video_output: FfiVideoOutputMode::EncodedAnnexB,
        audio_output: FfiAudioOutputMode::Disabled,
    };

    let client = WlcastClient::connect(cfg, handler).expect("connect WlcastClient over iroh");

    let (lock, cv) = &*shared;
    let deadline = Instant::now() + Duration::from_secs(10);

    {
        let mut st = lock.lock().unwrap();
        while !st.connected {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for on_connected");
            st = cv.wait_timeout(st, rem).unwrap().0;
        }
    }

    client.send_client_hello(
        vec![FfiDisplayInfo {
            w: 1920,
            h: 1080,
            scale: 1.0,
        }],
        None,
    );
    client.request_keyframe();

    {
        let mut st = lock.lock().unwrap();
        while !(st.window_created
            && st.layout_changed
            && st.encoded_frames > 0
            && st.matched_layout_on_video)
        {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for FFI effects/video: connected={} win={} layout={} frames={} matched={}",
                st.connected,
                st.window_created,
                st.layout_changed,
                st.encoded_frames,
                st.matched_layout_on_video
            );
            st = cv.wait_timeout(st, rem).unwrap().0;
        }
        assert!(st.last_annexb_len > 0);
    }

    assert!(!client.windows().is_empty());
    assert!(client.active_layout().is_some());

    client.disconnect();
    server.stop();
}
