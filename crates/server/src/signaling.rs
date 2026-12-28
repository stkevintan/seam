use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use str0m::change::SdpOffer;
use str0m::{Candidate, RtcConfig};

use crate::session::run_session;
use crate::ServerConfig;

pub fn serve_loop(listener: TcpListener, config: ServerConfig, stop: Arc<AtomicBool>) {
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match stream {
            Ok(s) => {
                let cfg = config.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle_http(s, cfg) {
                        tracing::warn!("signaling request error: {e}");
                    }
                });
            }
            Err(e) => {
                tracing::warn!("accept error: {e}");
            }
        }
    }
}

fn handle_http(mut stream: TcpStream, config: ServerConfig) -> Result<(), String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut req_line = String::new();
    reader.read_line(&mut req_line).map_err(|e| e.to_string())?;
    if !req_line.starts_with("POST /offer") {
        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        return Ok(());
    }

    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }

    if content_len == 0 || content_len > 256 * 1024 {
        let resp = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        return Ok(());
    }

    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    let offer_sdp = String::from_utf8(body).map_err(|e| e.to_string())?;
    let offer = SdpOffer::from_sdp_string(&offer_sdp).map_err(|e| format!("bad offer: {e}"))?;

    let bind_ip = match config.advertise_ip {
        Some(ip) => ip,
        None => stream
            .local_addr()
            .map(|a| a.ip())
            .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
    };
    let socket = UdpSocket::bind((bind_ip, 0)).map_err(|e| e.to_string())?;
    let local_addr = socket.local_addr().map_err(|e| e.to_string())?;
    tracing::info!("new WebRTC session bound on UDP {local_addr}");

    let mut rtc = RtcConfig::new().build(Instant::now());
    let candidate = Candidate::host(local_addr, "udp").map_err(|e| e.to_string())?;
    rtc.add_local_candidate(candidate);

    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| format!("accept_offer failed: {e}"))?;
    let answer_sdp = answer.to_sdp_string();

    std::thread::Builder::new()
        .name("seam-session".into())
        .spawn(move || run_session(rtc, socket, config))
        .map_err(|e| e.to_string())?;

    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        answer_sdp.len()
    );
    stream.write_all(header.as_bytes()).map_err(|e| e.to_string())?;
    stream.write_all(answer_sdp.as_bytes()).map_err(|e| e.to_string())?;
    Ok(())
}
