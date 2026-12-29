use std::net::{IpAddr, SocketAddr};

use seam_client::app::{run_gui, ConnectConfig};
use seam_client::webrtc::ClientConnection;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    str0m::crypto::from_feature_flags().install_process_default();

    let mut server: SocketAddr = "127.0.0.1:9000".parse().unwrap();
    let mut local_ip: Option<IpAddr> = None;
    let mut auth_token: Option<String> = std::env::var("SEAM_TOKEN").ok().filter(|s| !s.is_empty());
    let mut force_software = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--server" => {
                if let Some(v) = args.next() {
                    let clean = v.strip_prefix("http://").unwrap_or(&v);
                    server = clean.parse().expect("invalid --server host:port");
                }
            }
            "--local-ip" => {
                if let Some(v) = args.next() {
                    local_ip = Some(v.parse().expect("invalid --local-ip"));
                }
            }
            "--token" => {
                if let Some(v) = args.next() {
                    if !v.is_empty() {
                        auth_token = Some(v);
                    }
                }
            }
            "--software" => force_software = true,
            _ => {}
        }
    }

    let local_ip = local_ip.unwrap_or_else(|| detect_outbound_ip(server));
    tracing::info!(
        "seam-client {} (m3-v3) connecting to seam-server at {server} from local IP {local_ip} ...",
        env!("CARGO_PKG_VERSION")
    );
    let conn = ClientConnection::connect(server, local_ip, auth_token.as_deref())
        .expect("WebRTC connection failed");
    let connect_cfg = ConnectConfig {
        server,
        local_ip,
        auth_token,
    };
    run_gui(conn, connect_cfg, force_software).expect("GUI exited with error");
}

fn detect_outbound_ip(target: SocketAddr) -> IpAddr {
    let bind_any: SocketAddr = if target.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    if let Ok(sock) = std::net::UdpSocket::bind(bind_any) {
        if sock.connect(target).is_ok() {
            if let Ok(addr) = sock.local_addr() {
                return addr.ip();
            }
        }
    }
    "127.0.0.1".parse().unwrap()
}
