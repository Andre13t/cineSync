use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Mutex};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelStatus {
    pub active: bool,
    pub provider: Option<String>,
    pub public_url: Option<String>,
    pub status_text: String,
    pub cloudflared_available: bool,
    pub ssh_available: bool,
}

struct TunnelInner {
    child: Option<Child>,
    provider: Option<String>,
    public_url: Option<String>,
    status_text: String,
}

#[derive(Clone)]
pub struct TunnelManager {
    inner: Arc<Mutex<TunnelInner>>,
    cloudflared_bin: Option<PathBuf>,
    ssh_bin: Option<PathBuf>,
}

impl TunnelManager {
    pub fn new(initial_public_url: Option<String>) -> Self {
        let cloudflared_bin = find_cloudflared_binary();
        let ssh_bin = find_ssh_binary();
        let status_text = if initial_public_url.is_some() {
            "URL pública configurada via linha de comando.".into()
        } else if cloudflared_bin.is_some() {
            "Pronto para gerar link público via Cloudflare Tunnel (1 clique).".into()
        } else if ssh_bin.is_some() {
            "Pronto para gerar link público via túnel SSH (localhost.run).".into()
        } else {
            "Nenhum cliente de túnel encontrado (cloudflared ou ssh).".into()
        };

        Self {
            inner: Arc::new(Mutex::new(TunnelInner {
                child: None,
                provider: initial_public_url.as_ref().map(|_| "Manual".into()),
                public_url: initial_public_url,
                status_text,
            })),
            cloudflared_bin,
            ssh_bin,
        }
    }

    pub fn cloudflared_path(&self) -> Option<&PathBuf> {
        self.cloudflared_bin.as_ref()
    }

    pub async fn status(&self) -> TunnelStatus {
        let mut g = self.inner.lock().await;
        // Reap exited child if any
        if let Some(ref mut child) = g.child {
            if let Ok(Some(code)) = child.try_wait() {
                g.child = None;
                g.public_url = None;
                g.provider = None;
                g.status_text = format!("Túnel encerrado (código {}).", code);
            }
        }
        TunnelStatus {
            active: g.child.is_some() && g.public_url.is_some(),
            provider: g.provider.clone(),
            public_url: g.public_url.clone(),
            status_text: g.status_text.clone(),
            cloudflared_available: self.cloudflared_bin.is_some(),
            ssh_available: self.ssh_bin.is_some(),
        }
    }

    pub async fn active_public_url(&self) -> Option<String> {
        self.status().await.public_url
    }

    pub async fn start(&self, port: u16, preferred_provider: Option<&str>) -> Result<TunnelStatus, String> {
        // Check if already active
        {
            let cur = self.status().await;
            if cur.active {
                return Ok(cur);
            }
        }

        // Stop any stale child first
        self.stop().await;

        let use_ssh = preferred_provider == Some("ssh")
            || (self.cloudflared_bin.is_none() && self.ssh_bin.is_some());

        let (provider_name, mut cmd) = if !use_ssh {
            let Some(ref bin) = self.cloudflared_bin else {
                return Err("cloudflared não encontrado no computador.".into());
            };
            let mut c = Command::new(bin);
            c.arg("tunnel")
                .arg("--url")
                .arg(format!("http://127.0.0.1:{}", port))
                .arg("--no-autoupdate")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            ("Cloudflare Quick Tunnel".to_string(), c)
        } else {
            let Some(ref bin) = self.ssh_bin else {
                return Err("Nem cloudflared nem ssh encontrados para abrir túnel público.".into());
            };
            let mut c = Command::new(bin);
            c.arg("-o")
                .arg("StrictHostKeyChecking=accept-new")
                .arg("-o")
                .arg("ServerAliveInterval=30")
                .arg("-o")
                .arg("ExitOnForwardFailure=yes")
                .arg("-R")
                .arg(format!("80:127.0.0.1:{}", port))
                .arg("nokey@localhost.run")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            ("SSH Tunnel (localhost.run)".to_string(), c)
        };

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Falha ao iniciar {}: {}", provider_name, e))?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (tx, rx) = oneshot::channel::<String>();
        let tx_shared = Arc::new(std::sync::Mutex::new(Some(tx)));

        if let Some(out) = stdout {
            let tx_c = tx_shared.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(out).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if let Some(url) = extract_tunnel_url(&line) {
                        if let Ok(mut guard) = tx_c.lock() {
                            if let Some(sender) = guard.take() {
                                let _ = sender.send(url);
                            }
                        }
                    }
                }
            });
        }

        if let Some(err) = stderr {
            let tx_c = tx_shared.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(err).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if let Some(url) = extract_tunnel_url(&line) {
                        if let Ok(mut guard) = tx_c.lock() {
                            if let Some(sender) = guard.take() {
                                let _ = sender.send(url);
                            }
                        }
                    }
                }
            });
        }

        {
            let mut g = self.inner.lock().await;
            g.child = Some(child);
            g.provider = Some(provider_name.clone());
            g.status_text = format!("Conectando {}...", provider_name);
        }

        match tokio::time::timeout(Duration::from_secs(22), rx).await {
            Ok(Ok(url)) => {
                info!("Túnel público ativo ({}): {}", provider_name, url);
                let mut g = self.inner.lock().await;
                g.public_url = Some(url.clone());
                g.status_text = format!("Túnel ativo via {}", provider_name);
                drop(g);
                Ok(self.status().await)
            }
            _ => {
                warn!("Timeout aguardando URL pública do {}", provider_name);
                self.stop().await;
                Err(format!(
                    "Tempo esgotado aguardando URL pública do {}. Verifique sua conexão com a internet e tente novamente.",
                    provider_name
                ))
            }
        }
    }

    pub async fn stop(&self) {
        let mut g = self.inner.lock().await;
        if let Some(mut child) = g.child.take() {
            let _ = child.kill().await;
        }
        g.public_url = None;
        g.provider = None;
        g.status_text = "Túnel público parado.".into();
    }
}

/// Extract the public HTTPS URL printed by `cloudflared` or `localhost.run`.
pub fn extract_tunnel_url(line: &str) -> Option<String> {
    for raw_token in line.split_whitespace() {
        let cleaned = raw_token.trim_matches(|c: char| {
            matches!(c, '|' | '(' | ')' | '[' | ']' | '"' | '\'' | ',' | ';' | '<' | '>')
        });
        if !cleaned.starts_with("https://") {
            continue;
        }
        let host = cleaned.trim_start_matches("https://").split('/').next().unwrap_or("");
        if host.ends_with(".trycloudflare.com")
            || host.ends_with(".lhr.life")
            || host.ends_with(".localhost.run")
        {
            // Ignore bare documentation links like https://trycloudflare.com
            if host.split('.').count() >= 3 {
                return Some(format!("https://{}", host));
            }
        }
    }
    None
}

/// Search portable project `tools/`, system PATH, and common Windows install directories for `cloudflared`.
pub fn find_cloudflared_binary() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = vec![
        PathBuf::from("tools/cloudflared.exe"),
        PathBuf::from("tools/cloudflared"),
        PathBuf::from("../../tools/cloudflared.exe"),
    ];

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("cloudflared.exe"));
            candidates.push(dir.join("cloudflared"));
            candidates.push(dir.join("tools").join("cloudflared.exe"));
            candidates.push(dir.join("tools").join("cloudflared"));
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                candidates.push(root.join("tools").join("cloudflared.exe"));
                candidates.push(root.join("tools").join("cloudflared"));
            }
        }
    }

    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(&local_app)
                .join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join("cloudflared.exe"),
        );
    }

    candidates.push(PathBuf::from(r"C:\Program Files (x86)\cloudflared\cloudflared.exe"));
    candidates.push(PathBuf::from(r"C:\Program Files\cloudflared\cloudflared.exe"));

    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }

    // Finally check PATH
    if StdCommand::new("cloudflared")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return Some(PathBuf::from("cloudflared"));
    }

    None
}

pub fn find_ssh_binary() -> Option<PathBuf> {
    let win_ssh = PathBuf::from(r"C:\Windows\System32\OpenSSH\ssh.exe");
    if win_ssh.is_file() {
        return Some(win_ssh);
    }
    if StdCommand::new("ssh")
        .arg("-V")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
    {
        return Some(PathBuf::from("ssh"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::extract_tunnel_url;

    #[test]
    fn extracts_cloudflare_quick_tunnel_url() {
        let line = "2026-12-06T02:30:00Z INF |  https://cinema-rust-wasm.trycloudflare.com  |";
        assert_eq!(
            extract_tunnel_url(line).as_deref(),
            Some("https://cinema-rust-wasm.trycloudflare.com")
        );
    }

    #[test]
    fn extracts_localhost_run_url() {
        let line = "ab12cd34ef56.lhr.life tunneled with tls termination, https://ab12cd34ef56.lhr.life";
        assert_eq!(
            extract_tunnel_url(line).as_deref(),
            Some("https://ab12cd34ef56.lhr.life")
        );
    }
}
