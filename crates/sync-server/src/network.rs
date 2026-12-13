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

/// Find a portable or system-installed binary (`ffmpeg` or `ffprobe`).
/// Search order:
/// 1. Same directory as the running executable (standalone release package)
/// 2. `<exe_dir>/tools/`
/// 3. `./tools/` and `./` (workspace checkout)
/// 4. System `PATH`
pub fn find_tool_binary(base_name: &str) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let file_name = format!("{}.exe", base_name);
    #[cfg(not(target_os = "windows"))]
    let file_name = base_name.to_string();

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(&file_name));
            candidates.push(dir.join("tools").join(&file_name));
        }
    }
    candidates.push(PathBuf::from("tools").join(&file_name));
    candidates.push(PathBuf::from("..").join("..").join("tools").join(&file_name));
    candidates.push(PathBuf::from(&file_name));

    for path in candidates {
        if path.is_file() {
            return Some(path);
        }
    }

    let ok_in_path = Command::new(base_name)
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if ok_in_path {
        Some(PathBuf::from(base_name))
    } else {
        None
    }
}

/// Locate `ffmpeg` (portable next to executable, in `tools/`, or in PATH).
pub fn find_ffmpeg_binary() -> Option<PathBuf> {
    find_tool_binary("ffmpeg")
}

/// Locate `ffprobe` (portable next to executable, in `tools/`, or in PATH).
pub fn find_ffprobe_binary() -> Option<PathBuf> {
    find_tool_binary("ffprobe")
}

/// Detect whether `ffmpeg` is available (portable or PATH).
pub fn detect_ffmpeg_available() -> bool {
    find_ffmpeg_binary().is_some()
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
