//! Pluggable transport abstractions and iroh QUIC backend for `wlcast`.

#[cfg(feature = "iroh")]
pub mod iroh_backend;

#[cfg(feature = "iroh")]
pub use iroh_backend::{
    is_iroh_target, load_or_generate_secret_key, spawn_iroh_server, IrohClientConfig,
    IrohClientEvent, IrohClientHandle, IrohClientSession, IrohRelayConfig, IrohServerConfig,
    IrohServerHandle, IrohServerTransport, IrohTicket, WLCAST_IROH_ALPN, WLCAST_IROH_TICKET_PREFIX,
};

use std::time::Duration;
use wlcast_proto::{C2S, S2C};

/// Events delivered by a [`ServerTransport`] to the server session loop.
#[derive(Debug)]
pub enum ServerTransportEvent {
    /// Control / input / clipboard / bulk message received from the client.
    Control(C2S),
    /// Upstream microphone PCMU packet (8 kHz mono G.711 u-law).
    MicPcmu(Vec<u8>),
    /// Client requested an immediate H.264 IDR keyframe (e.g. RTCP PLI or QUIC control).
    RequestKeyframe,
    /// Optional human-readable bandwidth estimate for logging.
    BitrateEstimate(String),
    /// Peer disconnected or fatal transport error occurred.
    Disconnected,
}

/// Transport-agnostic server-side link consumed by `wlcast-server`'s session loop.
pub trait ServerTransport {
    /// Returns `true` once the control channel is open and ready to receive `S2C` messages.
    fn is_control_ready(&self) -> bool;

    /// Returns `true` once the video path is ready to accept H.264 Annex-B Access Units.
    fn is_video_ready(&self) -> bool;

    /// Returns `true` once the audio path is ready to accept PCMU packets.
    fn is_audio_ready(&self) -> bool;

    /// Send an `S2C` control message (`bulk = true` hints that it may use the bulk channel).
    fn send_control(&mut self, msg: &S2C, bulk: bool);

    /// Send a single encoded H.264 Annex-B Access Unit (already prefixed with epoch SEI NALU).
    fn send_video_au(&mut self, annexb_with_sei: Vec<u8>) -> Result<(), String>;

    /// Send a single 8 kHz mono PCMU audio packet.
    fn send_audio_pcmu(&mut self, pcmu: Vec<u8>);

    /// Drive underlying I/O (waiting at most `max_wait`) and collect inbound transport events.
    fn poll_events(&mut self, max_wait: Duration) -> Vec<ServerTransportEvent>;
}
