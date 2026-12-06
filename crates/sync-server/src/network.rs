use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;
use std::process::Command;

/// Detect the primary local LAN IPv4 address without sending any packets.
pub fn detect_lan_ips() -> Vec<String> {
    let mut ips = Vec::new();
    for target in ["8.8.8.8:80", "1.1.1.1:80", "192.168.1.1:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(addr) = sock.local_addr() {
                    if let IpAddr::V4(v4) = addr.ip() {
                        if !v4.is_loopback() && !v4.is_unspecified() {
                            let s = v4.to_string();
                            if !ips.contains(&s) {
                                ips.push(s);
                            }
                        }
                    }
                }
            }
        }
    }
    ips
}

/// Detect whether `ffmpeg` is available on the host's PATH.
pub fn detect_ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Choose a sensible default media browsing directory for the Host.
pub fn default_media_dir() -> PathBuf {
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        let home_path = PathBuf::from(home);
        for sub in ["Videos", "Downloads", "Movies"] {
            let candidate = home_path.join(sub);
            if candidate.is_dir() {
                return candidate;
            }
        }
        if home_path.is_dir() {
            return home_path;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
