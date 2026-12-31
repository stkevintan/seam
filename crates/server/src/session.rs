use std::io::ErrorKind;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use wlcast_proto::{
    build_epoch_sei_nalu, decode_c2s, encode_s2c, C2S, ChromaFormat, DC_BULK, DC_CTRL, DC_INPUT,
    DC_POINTER, S2C, VideoCodec,
};
use str0m::channel::ChannelId;
use str0m::media::{MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc};

use crate::apps::{launch_desktop_app, scan_desktop_apps, DesktopApp};
use crate::audio::{spawn_pulse_pcmu_capture, spawn_pulse_pcmu_mic_sink};
use crate::encoder::{create_encoder, EncodedFrame};
use crate::scene::DemoScene;
use crate::source::WindowSource;
use crate::url_router::{open_url_in_remote_browser, UrlForwardHub};
use crate::wayland_source::{WaylandCompositorHandle, WaylandWindowSource};
use crate::x11_source::X11CompositeSource;
use crate::{session_env_overrides, CaptureMode, ServerConfig};

struct SessionUrlGuard {
    hub: Arc<UrlForwardHub>,
    session_id: u64,
}

impl Drop for SessionUrlGuard {
    fn drop(&mut self) {
        self.hub.unregister_session(self.session_id);
    }
}

struct EncodeJob {
    rgba: Vec<u8>,
    width: usize,
    height: usize,
    epoch: u32,
    force_keyframe: bool,
}

struct AsyncEncoder {
    slot: Arc<(Mutex<Option<EncodeJob>>, Condvar)>,
    stop: Arc<AtomicBool>,
    rx: mpsc::Receiver<Vec<EncodedFrame>>,
    _worker: std::thread::JoinHandle<()>,
}

impl AsyncEncoder {
    fn spawn(mut encoder: Box<dyn crate::encoder::VideoEncoder>) -> Result<Self, String> {
        let slot: Arc<(Mutex<Option<EncodeJob>>, Condvar)> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<Vec<EncodedFrame>>();

        let slot_w = slot.clone();
        let stop_w = stop.clone();
        let worker = std::thread::Builder::new()
            .name("seam-encoder".into())
            .spawn(move || {
                loop {
                    let job = {
                        let (lock, cvar) = &*slot_w;
                        let mut guard = lock.lock().unwrap();
                        while guard.is_none() && !stop_w.load(Ordering::Relaxed) {
                            guard = cvar.wait(guard).unwrap();
                        }
                        if stop_w.load(Ordering::Relaxed) {
                            return;
                        }
                        guard.take()
                    };
                    if let Some(job) = job {
                        if job.force_keyframe {
                            encoder.force_keyframe();
                        }
                        match encoder.encode_rgba(&job.rgba, job.width, job.height, job.epoch) {
                            Ok(frames) if !frames.is_empty() => {
                                if tx.send(frames).is_err() {
                                    return;
                                }
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!("encode error: {e}"),
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn seam-encoder thread failed: {e}"))?;

        Ok(Self {
            slot,
            stop,
            rx,
            _worker: worker,
        })
    }

    fn submit(&self, rgba: &[u8], width: usize, height: usize, epoch: u32, force_keyframe: bool) {
        let (lock, cvar) = &*self.slot;
        let mut guard = lock.lock().unwrap();
        let keep_kf = force_keyframe || guard.as_ref().is_some_and(|j| j.force_keyframe);
        let mut buf = guard.take().map(|j| j.rgba).unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(rgba);
        *guard = Some(EncodeJob {
            rgba: buf,
            width,
            height,
            epoch,
            force_keyframe: keep_kf,
        });
        cvar.notify_one();
    }
}

impl Drop for AsyncEncoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let (lock, cvar) = &*self.slot;
        let _guard = lock.lock().unwrap();
        cvar.notify_one();
    }
}

pub fn run_session(
    mut rtc: Rtc,
    socket: UdpSocket,
    config: ServerConfig,
    wayland: Option<WaylandCompositorHandle>,
    url_hub: Arc<UrlForwardHub>,
) {
    let (url_session_id, url_rx) = url_hub.register_session();
    let _url_guard = SessionUrlGuard {
        hub: url_hub.clone(),
        session_id: url_session_id,
    };
    let env_overrides = session_env_overrides(
        &config.mode,
        url_hub.socket_path(),
        wayland.as_ref().and_then(|h| h.socket_name()),
    );
    let mut cached_apps: Vec<DesktopApp> = if matches!(config.mode, CaptureMode::Demo) {
        Vec::new()
    } else {
        scan_desktop_apps()
    };
    let encoder = match create_encoder(
        config.encoder,
        config.atlas_w as usize,
        config.atlas_h as usize,
        config.fps,
        config.bitrate_bps,
    ) {
        Ok(e) => {
            tracing::info!("session encoder active: {} (async dirty-only)", e.name());
            e
        }
        Err(err) => {
            tracing::error!("encoder init failed: {err}");
            return;
        }
    };
    let async_enc = match AsyncEncoder::spawn(encoder) {
        Ok(a) => a,
        Err(err) => {
            tracing::error!("{err}");
            return;
        }
    };

    let mut source: Box<dyn WindowSource> = match &config.mode {
        CaptureMode::Demo => Box::new(DemoScene::new(config.atlas_w, config.atlas_h)),
        CaptureMode::X11 { display } => {
            match X11CompositeSource::connect(
                display.as_deref(),
                config.atlas_w,
                config.atlas_h,
                config.x11_scale,
            ) {
                Ok(src) => Box::new(src),
                Err(err) => {
                    tracing::error!("X11 capture backend init failed: {err}");
                    return;
                }
            }
        }
        CaptureMode::Wayland { .. } => {
            let Some(handle) = wayland else {
                tracing::error!("Wayland capture backend missing compositor handle");
                return;
            };
            match WaylandWindowSource::attach(handle, config.atlas_w, config.atlas_h) {
                Ok(src) => Box::new(src),
                Err(err) => {
                    tracing::error!("Wayland capture backend init failed: {err}");
                    return;
                }
            }
        }
    };
    let audio_rx = spawn_pulse_pcmu_capture();
    let mic_tx = spawn_pulse_pcmu_mic_sink();
    let mut mic_frames_rx: u64 = 0;
    let mut audio_pts: u64 = 0;
    let mut video_mid: Option<Mid> = None;
    let mut audio_mid: Option<Mid> = None;
    let mut ctrl_ch: Option<ChannelId> = None;
    let mut input_ch: Option<ChannelId> = None;
    let mut pointer_ch: Option<ChannelId> = None;
    let mut bulk_ch: Option<ChannelId> = None;
    let mut sent_initial = false;

    let frame_interval = Duration::from_secs_f64(1.0 / config.fps.max(1) as f64);
    let keepalive_interval = Duration::from_secs(2);
    let mut next_frame_at = Instant::now() + frame_interval;
    let mut last_encode_submit = Instant::now() - keepalive_interval;
    let mut last_encoded_epoch: u32 = u32::MAX;
    let mut pending_keyframe = false;
    let session_start = Instant::now();
    let mut last_stats_at = Instant::now();
    let mut stat_frames: u64 = 0;
    let mut stat_skipped: u64 = 0;
    let mut stat_write_err: u64 = 0;
    let mut stat_pli_rx: u64 = 0;
    let mut stat_max_au: usize = 0;
    let mut last_bwe: Option<String> = None;
    let local_addr = socket.local_addr().unwrap();
    let mut buf = vec![0u8; 65536];

    loop {
        // 1. Always drain any queued inbound UDP packets (STUN keepalives, RTCP, DataChannel input)
        //    non-blockingly BEFORE encoding so slow CPU frames can never starve the network loop.
        let _ = socket.set_nonblocking(true);
        for _ in 0..64 {
            match socket.recv_from(&mut buf) {
                Ok((n, source)) => {
                    if let Ok(contents) = (&buf[..n]).try_into() {
                        let input = Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination: local_addr,
                                contents,
                            },
                        );
                        if let Err(e) = rtc.handle_input(input) {
                            tracing::error!("rtc receive error: {e}");
                            return;
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    tracing::error!("udp recv error: {e}");
                    return;
                }
            }
        }
        let _ = socket.set_nonblocking(false);

        let now = Instant::now();

        // Drain any captured PulseAudio PCMU frames (20ms / 160 samples @ 8kHz).
        if let (Some(mid), Some(rx)) = (audio_mid, audio_rx.as_ref()) {
            while let Ok(pkt) = rx.try_recv() {
                if let Some(writer) = rtc.writer(mid) {
                    let pt = writer
                        .payload_params()
                        .find(|p| p.spec().codec == str0m::format::Codec::PCMU)
                        .map(|p| p.pt());
                    if let Some(pt) = pt {
                        let time = MediaTime::new(audio_pts, str0m::media::Frequency::EIGHT_KHZ);
                        audio_pts = audio_pts.saturating_add(pkt.len() as u64);
                        let _ = writer.write(pt, now, time, pkt);
                    }
                }
            }
        }

        // Drain any encoded video frames produced asynchronously by the encoder worker.
        if let Some(mid) = video_mid {
            while let Ok(frames) = async_enc.rx.try_recv() {
                let emit_now = Instant::now();
                for frame in frames {
                    if frame.annex_b.is_empty() {
                        continue;
                    }
                    let sei = build_epoch_sei_nalu(frame.epoch);
                    let mut au = Vec::with_capacity(sei.len() + frame.annex_b.len());
                    au.extend_from_slice(&sei);
                    au.extend_from_slice(&frame.annex_b);

                    if let Some(writer) = rtc.writer(mid) {
                        let pt = writer
                            .payload_params()
                            .find(|p| p.spec().codec == str0m::format::Codec::H264)
                            .map(|p| p.pt());
                        if let Some(pt) = pt {
                            let pts_90k =
                                (emit_now.saturating_duration_since(session_start).as_secs_f64()
                                    * 90_000.0) as u64;
                            let time = MediaTime::new(pts_90k, str0m::media::Frequency::NINETY_KHZ);
                            let au_len = au.len();
                            stat_max_au = stat_max_au.max(au_len);
                            if let Err(e) = writer.write(pt, emit_now, time, au) {
                                stat_write_err += 1;
                                tracing::debug!("video write skipped: {e}");
                            } else {
                                stat_frames += 1;
                            }
                        }
                    }
                }
            }
        }

        // Drain any forwarded URLs from the local `--open-url` IPC socket.
        if let Some(cid) = ctrl_ch {
            while let Ok(url) = url_rx.try_recv() {
                send_s2c(&mut rtc, cid, &S2C::OpenUrl { url });
            }
        }

        // Produce next video frame if media & ctrl channel are ready (dirty-only + async encode).
        if sent_initial && (pending_keyframe || now >= next_frame_at) {
            let (events, snap) = source.step_frame();
            for ev in events {
                let target = match &ev {
                    S2C::ClipboardUpdate { .. } | S2C::BulkChunk { .. } => bulk_ch.or(ctrl_ch),
                    _ => ctrl_ch,
                };
                if let Some(cid) = target {
                    send_s2c(&mut rtc, cid, &ev);
                }
            }
            if video_mid.is_some() {
                let dirty = source.take_dirty();
                let epoch_changed = snap.epoch != last_encoded_epoch;
                let keepalive = now.saturating_duration_since(last_encode_submit) >= keepalive_interval;
                if pending_keyframe || dirty || epoch_changed || keepalive {
                    let (aw, ah) = source.atlas_dims();
                    async_enc.submit(source.atlas_rgba(), aw, ah, snap.epoch, pending_keyframe);
                    pending_keyframe = false;
                    last_encoded_epoch = snap.epoch;
                    last_encode_submit = now;
                } else {
                    stat_skipped += 1;
                }
            }
            next_frame_at = Instant::now() + frame_interval;
            if now.saturating_duration_since(last_stats_at) >= Duration::from_secs(5) {
                tracing::info!(
                    "video stats (5s): frames={} skipped={} max_au={}B write_err={} pli_rx={} bwe={:?}",
                    stat_frames,
                    stat_skipped,
                    stat_max_au,
                    stat_write_err,
                    stat_pli_rx,
                    last_bwe
                );
                stat_frames = 0;
                stat_skipped = 0;
                stat_write_err = 0;
                stat_pli_rx = 0;
                stat_max_au = 0;
                last_stats_at = now;
            }
        }

        // Drain str0m outputs.
        let rtc_timeout = match rtc.poll_output() {
            Ok(Output::Timeout(t)) => t,
            Ok(Output::Transmit(tx)) => {
                let _ = socket.send_to(&tx.contents, tx.destination);
                continue;
            }
            Ok(Output::Event(ev)) => {
                match ev {
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        tracing::info!("peer disconnected");
                        return;
                    }
                    Event::MediaAdded(m) if m.kind == MediaKind::Video => {
                        tracing::info!("video media added: {:?}", m.mid);
                        video_mid = Some(m.mid);
                    }
                    Event::MediaAdded(m) if m.kind == MediaKind::Audio => {
                        tracing::info!("audio media added: {:?}", m.mid);
                        audio_mid = Some(m.mid);
                    }
                    Event::MediaData(data) if Some(data.mid) == audio_mid => {
                        if !data.data.is_empty() {
                            mic_frames_rx += 1;
                            if mic_frames_rx == 1 || mic_frames_rx % 250 == 0 {
                                tracing::info!(
                                    "WebRTC mic PCMU frames received: {} (last={}B, sink={})",
                                    mic_frames_rx,
                                    data.data.len(),
                                    mic_tx.is_some()
                                );
                            }
                            if let Some(ref tx) = mic_tx {
                                let _ = tx.try_send(data.data.to_vec());
                            }
                        }
                    }
                    Event::KeyframeRequest(_) => {
                        stat_pli_rx += 1;
                        pending_keyframe = true;
                    }
                    Event::EgressBitrateEstimate(bwe) => {
                        last_bwe = Some(format!("{bwe:?}"));
                    }
                    Event::ChannelOpen(cid, label) => {
                        tracing::info!("datachannel open: {label} ({cid:?})");
                        match label.as_str() {
                            DC_CTRL => {
                                ctrl_ch = Some(cid);
                                if !sent_initial {
                                    send_s2c(
                                        &mut rtc,
                                        cid,
                                        &S2C::ServerHello {
                                            session_id: 1,
                                            video_codec: VideoCodec::H264,
                                            chroma: ChromaFormat::Yuv420,
                                            supports_audio: audio_rx.is_some(),
                                        },
                                    );
                                    for m in source.initial_messages() {
                                        send_s2c(&mut rtc, cid, &m);
                                    }
                                    if !cached_apps.is_empty() {
                                        send_s2c(
                                            &mut rtc,
                                            cid,
                                            &S2C::AppList {
                                                apps: cached_apps
                                                    .iter()
                                                    .map(|a| a.entry.clone())
                                                    .collect(),
                                            },
                                        );
                                    }
                                    pending_keyframe = true;
                                    sent_initial = true;
                                }
                            }
                            DC_INPUT => input_ch = Some(cid),
                            DC_POINTER => pointer_ch = Some(cid),
                            DC_BULK => bulk_ch = Some(cid),
                            _ => {}
                        }
                    }
                    Event::ChannelData(cd) => {
                        if Some(cd.id) == input_ch
                            || Some(cd.id) == pointer_ch
                            || Some(cd.id) == ctrl_ch
                            || Some(cd.id) == bulk_ch
                        {
                            if let Ok(msg) = decode_c2s(&cd.data) {
                                match msg {
                                    C2S::Ping { seq } => {
                                        if let Some(cid) = ctrl_ch {
                                            send_s2c(&mut rtc, cid, &S2C::Pong { seq });
                                        }
                                    }
                                    C2S::RequestAppList => {
                                        if !matches!(config.mode, CaptureMode::Demo) {
                                            cached_apps = scan_desktop_apps();
                                        }
                                        if let Some(cid) = ctrl_ch {
                                            send_s2c(
                                                &mut rtc,
                                                cid,
                                                &S2C::AppList {
                                                    apps: cached_apps
                                                        .iter()
                                                        .map(|a| a.entry.clone())
                                                        .collect(),
                                                },
                                            );
                                        }
                                    }
                                    C2S::LaunchApp { id } => {
                                        if let Some(app) =
                                            cached_apps.iter().find(|a| a.entry.id == id)
                                        {
                                            let env_refs: Vec<(&str, String)> = env_overrides
                                                .iter()
                                                .map(|(k, v)| (k.as_str(), v.clone()))
                                                .collect();
                                            match launch_desktop_app(app, &env_refs) {
                                                Ok(()) => tracing::info!(
                                                    "launched remote desktop app '{}' ({})",
                                                    app.entry.name,
                                                    app.entry.id
                                                ),
                                                Err(e) => tracing::warn!("{e}"),
                                            }
                                        } else {
                                            tracing::warn!(
                                                "ignoring C2S::LaunchApp for unknown desktop id '{id}'"
                                            );
                                        }
                                    }
                                    C2S::SetUrlForwarding { enabled } => {
                                        tracing::info!(
                                            "client set local URL forwarding enabled={enabled}"
                                        );
                                        url_hub.set_client_enabled(enabled);
                                    }
                                    C2S::OpenUrlRemote { url } => {
                                        let env_refs: Vec<(&str, String)> = env_overrides
                                            .iter()
                                            .map(|(k, v)| (k.as_str(), v.clone()))
                                            .collect();
                                        if let Err(e) = open_url_in_remote_browser(
                                            &url,
                                            url_hub.config().remote_browser.as_deref(),
                                            &env_refs,
                                        ) {
                                            tracing::warn!("{e}");
                                        }
                                    }
                                    other => {
                                        let evs = source.handle_input(other);
                                        if let Some(cid) = ctrl_ch {
                                            for e in evs {
                                                send_s2c(&mut rtc, cid, &e);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            }
            Err(e) => {
                tracing::error!("rtc poll_output error: {e}");
                return;
            }
        };

        let wake_at = if sent_initial {
            rtc_timeout.min(next_frame_at)
        } else {
            rtc_timeout
        };
        let wait = wake_at.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            if let Err(e) = rtc.handle_input(Input::Timeout(Instant::now())) {
                tracing::error!("rtc timeout error: {e}");
                return;
            }
            continue;
        }

        let _ = socket.set_read_timeout(Some(wait.min(Duration::from_millis(8))));
        match socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                if let Ok(contents) = (&buf[..n]).try_into() {
                    let input = Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source,
                            destination: local_addr,
                            contents,
                        },
                    );
                    if let Err(e) = rtc.handle_input(input) {
                        tracing::error!("rtc receive error: {e}");
                        return;
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                if let Err(e) = rtc.handle_input(Input::Timeout(Instant::now())) {
                    tracing::error!("rtc timeout error: {e}");
                    return;
                }
            }
            Err(e) => {
                tracing::error!("udp recv error: {e}");
                return;
            }
        }
    }
}

fn send_s2c(rtc: &mut Rtc, cid: ChannelId, msg: &S2C) {
    if let Ok(bytes) = encode_s2c(msg) {
        if let Some(mut ch) = rtc.channel(cid) {
            let _ = ch.write(true, &bytes);
        }
    }
}
