use std::io::ErrorKind;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use seam_proto::{
    build_epoch_sei_nalu, decode_c2s, encode_s2c, C2S, ChromaFormat, DC_CTRL, DC_INPUT,
    DC_POINTER, S2C, VideoCodec,
};
use str0m::channel::ChannelId;
use str0m::media::{MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc};

use crate::encoder::{OpenH264Encoder, VideoEncoder};
use crate::scene::DemoScene;
use crate::ServerConfig;

pub fn run_session(mut rtc: Rtc, socket: UdpSocket, config: ServerConfig) {
    let mut encoder = match OpenH264Encoder::new(
        config.atlas_w as usize,
        config.atlas_h as usize,
        config.fps,
        2_500_000,
    ) {
        Ok(e) => e,
        Err(err) => {
            tracing::error!("encoder init failed: {err}");
            return;
        }
    };

    let mut scene = DemoScene::new(config.atlas_w, config.atlas_h);
    let mut video_mid: Option<Mid> = None;
    let mut ctrl_ch: Option<ChannelId> = None;
    let mut input_ch: Option<ChannelId> = None;
    let mut pointer_ch: Option<ChannelId> = None;
    let mut sent_initial = false;
    let mut last_pointer: (u32, f32, f32) = (1, 0.0, 0.0);

    let frame_interval = Duration::from_secs_f64(1.0 / config.fps.max(1) as f64);
    let mut next_frame_at = Instant::now() + frame_interval;
    let session_start = Instant::now();
    let local_addr = socket.local_addr().unwrap();
    let mut buf = vec![0u8; 65536];

    loop {
        let now = Instant::now();

        // Produce next video frame if media & ctrl channel are ready.
        if sent_initial && now >= next_frame_at {
            next_frame_at = now + frame_interval;
            let (events, snap) = scene.step_frame();
            if let Some(cid) = ctrl_ch {
                for ev in events {
                    send_s2c(&mut rtc, cid, &ev);
                }
            }
            if let Some(mid) = video_mid {
                let (aw, ah) = scene.atlas_dims();
                match encoder.encode_rgba(scene.atlas_rgba(), aw, ah) {
                    Ok(h264) if !h264.is_empty() => {
                        let sei = build_epoch_sei_nalu(snap.epoch);
                        let mut au = Vec::with_capacity(sei.len() + h264.len());
                        au.extend_from_slice(&sei);
                        au.extend_from_slice(&h264);

                        if let Some(writer) = rtc.writer(mid) {
                            let pt = writer
                                .payload_params()
                                .find(|p| p.spec().codec == str0m::format::Codec::H264)
                                .map(|p| p.pt());
                            if let Some(pt) = pt {
                                let pts_90k =
                                    (now.saturating_duration_since(session_start).as_secs_f64()
                                        * 90_000.0) as u64;
                                let time = MediaTime::new(pts_90k, str0m::media::Frequency::NINETY_KHZ);
                                if let Err(e) = writer.write(pt, now, time, au) {
                                    tracing::debug!("video write skipped: {e}");
                                }
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("encode error: {e}"),
                }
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
                    Event::KeyframeRequest(_) => {
                        encoder.force_keyframe();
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
                                            supports_audio: false,
                                        },
                                    );
                                    for m in scene.initial_messages() {
                                        send_s2c(&mut rtc, cid, &m);
                                    }
                                    encoder.force_keyframe();
                                    sent_initial = true;
                                }
                            }
                            DC_INPUT => input_ch = Some(cid),
                            DC_POINTER => pointer_ch = Some(cid),
                            _ => {}
                        }
                    }
                    Event::ChannelData(cd) => {
                        if Some(cd.id) == input_ch
                            || Some(cd.id) == pointer_ch
                            || Some(cd.id) == ctrl_ch
                        {
                            if let Ok(msg) = decode_c2s(&cd.data) {
                                match msg {
                                    C2S::PointerMove { win_id, x, y } => {
                                        last_pointer = (win_id, x, y);
                                    }
                                    C2S::PointerButton {
                                        win_id,
                                        button,
                                        pressed,
                                    } => {
                                        let (px, py) = if last_pointer.0 == win_id {
                                            (last_pointer.1, last_pointer.2)
                                        } else {
                                            (60.0, 60.0)
                                        };
                                        scene.on_pointer_button(win_id, px, py, pressed);
                                        tracing::info!(
                                            "pointer button win={win_id} btn={button} pressed={pressed} at=({px:.1},{py:.1}) total_clicks={}",
                                            scene.total_clicks()
                                        );
                                    }
                                    C2S::WindowResize { win_id, w, h, .. } => {
                                        let evs = scene.on_window_resize(win_id, w, h);
                                        if let Some(cid) = ctrl_ch {
                                            for e in evs {
                                                send_s2c(&mut rtc, cid, &e);
                                            }
                                        }
                                    }
                                    C2S::Ping { seq } => {
                                        if let Some(cid) = ctrl_ch {
                                            send_s2c(&mut rtc, cid, &S2C::Pong { seq });
                                        }
                                    }
                                    _ => {}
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

        let _ = socket.set_read_timeout(Some(wait.min(Duration::from_millis(50))));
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
