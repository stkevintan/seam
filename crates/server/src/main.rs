use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use seam_server::{spawn_server, CaptureMode, EncoderKind, ServerConfig, TlsServerConfig};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    str0m::crypto::from_feature_flags().install_process_default();

    let mut config = ServerConfig::default();
    if let Ok(tok) = std::env::var("SEAM_TOKEN") {
        if !tok.is_empty() {
            config.auth_token = Some(tok);
        }
    }
    if let Ok(domains) = std::env::var("SEAM_REMOTE_URL_DOMAINS") {
        for d in domains.split(',') {
            let d = d.trim();
            if !d.is_empty() {
                config.url_routing.remote_domains.push(d.to_string());
            }
        }
    }
    let mut open_url_arg: Option<String> = None;
    let mut mode_str = String::from("demo");
    let mut display: Option<String> = None;
    let mut wayland_socket: Option<String> = None;
    let mut xwayland = false;
    let mut atlas_override = false;
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_self_signed = false;
    let mut tls_sans: Vec<String> = Vec::new();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--listen" => {
                if let Some(v) = args.next() {
                    config.listen_addr = v.parse::<SocketAddr>().expect("invalid --listen addr");
                }
            }
            "--advertise-ip" => {
                if let Some(v) = args.next() {
                    config.advertise_ip = Some(v.parse::<IpAddr>().expect("invalid --advertise-ip"));
                }
            }
            "--udp-port-range" => {
                if let Some(v) = args.next() {
                    let (s, e) = if let Some((a, b)) = v.split_once('-') {
                        (
                            a.parse::<u16>().expect("invalid --udp-port-range start"),
                            b.parse::<u16>().expect("invalid --udp-port-range end"),
                        )
                    } else {
                        let p = v.parse::<u16>().expect("invalid --udp-port-range port");
                        (p, p)
                    };
                    assert!(s > 0 && s <= e, "invalid --udp-port-range {s}-{e}");
                    config.udp_port_range = Some((s, e));
                }
            }
            "--mode" => {
                if let Some(v) = args.next() {
                    mode_str = v;
                }
            }
            "--display" => {
                if let Some(v) = args.next() {
                    display = Some(v);
                }
            }
            "--wayland-socket" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        wayland_socket = Some(v);
                    }
                }
            }
            "--xwayland" => xwayland = true,
            "--atlas" => {
                if let Some(v) = args.next() {
                    if let Some((w, h)) = v.split_once('x') {
                        config.atlas_w = w.parse::<u16>().expect("invalid --atlas width");
                        config.atlas_h = h.parse::<u16>().expect("invalid --atlas height");
                        atlas_override = true;
                    } else {
                        panic!("--atlas expects WxH (e.g. 1920x1080)");
                    }
                }
            }
            "--fps" => {
                if let Some(v) = args.next() {
                    config.fps = v.parse::<u32>().expect("invalid --fps");
                }
            }
            "--bitrate" => {
                if let Some(v) = args.next() {
                    config.bitrate_bps = v.parse::<u32>().expect("invalid --bitrate");
                }
            }
            "--scale" => {
                if let Some(v) = args.next() {
                    let s = v.parse::<f32>().expect("invalid --scale");
                    assert!(
                        s.is_finite() && (0.25..=4.0).contains(&s),
                        "invalid --scale {s} (expected 0.25..=4.0)"
                    );
                    config.x11_scale = s;
                }
            }
            "--token" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        config.auth_token = Some(v);
                    }
                }
            }
            "--encoder" => {
                if let Some(v) = args.next() {
                    config.encoder = match v.as_str() {
                        "auto" => EncoderKind::Auto,
                        "nvenc" => EncoderKind::Nvenc,
                        "openh264" => EncoderKind::OpenH264,
                        other => panic!("unknown --encoder {other:?} (expected auto|nvenc|openh264)"),
                    };
                }
            }
            "--tls-cert" => {
                if let Some(v) = args.next() {
                    tls_cert = Some(PathBuf::from(v));
                }
            }
            "--tls-key" => {
                if let Some(v) = args.next() {
                    tls_key = Some(PathBuf::from(v));
                }
            }
            "--tls-self-signed" => tls_self_signed = true,
            "--tls-san" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        tls_sans.push(v);
                    }
                }
            }
            "--remote-url-domain" => {
                if let Some(v) = args.next() {
                    for part in v.split(',') {
                        let p = part.trim();
                        if !p.is_empty() {
                            config.url_routing.remote_domains.push(p.to_string());
                        }
                    }
                }
            }
            "--remote-browser" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        config.url_routing.remote_browser = Some(v);
                    }
                }
            }
            "--open-url-socket" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        config.url_routing.socket_path = Some(PathBuf::from(v));
                    }
                }
            }
            "--open-url" => {
                match args.next() {
                    Some(v) if !v.is_empty() => open_url_arg = Some(v),
                    _ => {
                        eprintln!("usage: seam-server --open-url <http(s)://...>");
                        std::process::exit(2);
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(url) = open_url_arg {
        if let Err(e) = seam_server::url_router::cli_open_url(
            &url,
            config.url_routing.socket_path.as_deref(),
            config.url_routing.remote_browser.as_deref(),
        ) {
            eprintln!("seam-server --open-url error: {e}");
            std::process::exit(1);
        }
        return;
    }

    config.tls = match (tls_cert, tls_key, tls_self_signed) {
        (Some(cert_path), Some(key_path), _) => Some(TlsServerConfig::PemFiles {
            cert_path,
            key_path,
        }),
        (Some(_), None, _) | (None, Some(_), _) => {
            panic!("--tls-cert and --tls-key must be provided together");
        }
        (None, None, true) => Some(TlsServerConfig::SelfSigned { sans: tls_sans }),
        (None, None, false) => None,
    };

    config.mode = match mode_str.as_str() {
        "x11" => {
            if !atlas_override {
                config.atlas_w = 1920;
                config.atlas_h = 1080;
            }
            CaptureMode::X11 { display }
        }
        "wayland" => {
            if !atlas_override {
                config.atlas_w = 1920;
                config.atlas_h = 1080;
            }
            CaptureMode::Wayland {
                socket: wayland_socket,
                xwayland,
            }
        }
        "demo" => CaptureMode::Demo,
        other => panic!("unknown --mode {other:?} (expected 'demo', 'x11', or 'wayland')"),
    };

    tracing::info!(
        "starting seam-server mode={:?} atlas={}x{} fps={} bitrate={} auth={}",
        config.mode,
        config.atlas_w,
        config.atlas_h,
        config.fps,
        config.bitrate_bps,
        if config.auth_token.is_some() { "bearer" } else { "none" }
    );

    let scheme = if config.tls.is_some() { "https" } else { "http" };
    let handle = spawn_server(config).expect("failed to start seam-server");
    tracing::info!(
        "seam-server signaling listening on {scheme}://{}/offer",
        handle.addr
    );

    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}
