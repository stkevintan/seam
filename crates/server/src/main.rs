use std::net::{IpAddr, SocketAddr};

use seam_server::{spawn_server, ServerConfig};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    str0m::crypto::from_feature_flags().install_process_default();

    let mut config = ServerConfig::default();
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
            "--fps" => {
                if let Some(v) = args.next() {
                    config.fps = v.parse::<u32>().expect("invalid --fps");
                }
            }
            _ => {}
        }
    }

    let handle = spawn_server(config).expect("failed to start seam-server");
    tracing::info!("seam-server signaling listening on http://{}/offer", handle.addr);

    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}
