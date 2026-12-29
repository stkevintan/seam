pub mod audio;
pub mod encoder;
pub mod scene;
pub mod session;
pub mod signaling;
pub mod source;
pub mod x11_source;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use encoder::EncoderKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureMode {
    Demo,
    X11 { display: Option<String> },
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub listen_addr: SocketAddr,
    /// Explicit ICE candidate IP to advertise; `None` auto-detects from the signaling socket's local IP.
    pub advertise_ip: Option<std::net::IpAddr>,
    /// Optional inclusive UDP port range for WebRTC media sockets (e.g. `58181..=58190` behind cloud NSGs).
    pub udp_port_range: Option<(u16, u16)>,
    /// Optional shared Bearer token required on `POST /offer` (`Authorization: Bearer <token>`).
    pub auth_token: Option<String>,
    pub mode: CaptureMode,
    pub encoder: EncoderKind,
    pub atlas_w: u16,
    pub atlas_h: u16,
    pub fps: u32,
    pub bitrate_bps: u32,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:9000".parse().unwrap(),
            advertise_ip: None,
            udp_port_range: None,
            auth_token: None,
            mode: CaptureMode::Demo,
            encoder: EncoderKind::Auto,
            atlas_w: 1280,
            atlas_h: 720,
            fps: 30,
            bitrate_bps: 3_500_000,
        }
    }
}

pub struct ServerHandle {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ServerHandle {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Poke the listener so accept() unblocks immediately.
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

pub fn spawn_server(config: ServerConfig) -> std::io::Result<ServerHandle> {
    let listener = std::net::TcpListener::bind(config.listen_addr)?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();

    let join = std::thread::Builder::new()
        .name("seam-signaling".into())
        .spawn(move || {
            signaling::serve_loop(listener, config, stop_clone);
        })?;

    Ok(ServerHandle {
        addr,
        stop,
        join: Some(join),
    })
}
