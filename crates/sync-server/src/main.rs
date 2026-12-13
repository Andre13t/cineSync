use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use sync_server::network::{
    default_media_dir, detect_ffmpeg_available, detect_lan_ips, find_ffmpeg_binary,
    find_ffprobe_binary,
};
use sync_server::state::AppState;
use sync_server::{build_router, embedded_dist};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "cinesync-server",
    about = "Servidor local Rust + WebAssembly para assistir .mkv/.mp4 em sincronia sub-frame com calibração para chamada de voz"
)]
struct Args {
    /// Endereço IP para escutar (0.0.0.0 permite acesso na LAN / túnel)
    #[arg(long, env = "CINESYNC_HOST", default_value = "0.0.0.0")]
    host: String,

    /// Porta HTTP/WebSocket local
    #[arg(short, long, env = "CINESYNC_PORT", default_value_t = 3000)]
    port: u16,

    /// Pasta inicial de mídia no computador do Host
    #[arg(long, env = "CINESYNC_MEDIA_DIR")]
    media_dir: Option<PathBuf>,

    /// URL pública opcional (ex: https://meu-tunel.trycloudflare.com) para gerar links de convite externos
    #[arg(long, env = "CINESYNC_PUBLIC_URL")]
    public_url: Option<String>,

    /// Abre automaticamente um túnel público (Cloudflare / SSH) ao iniciar o servidor
    #[arg(long, env = "CINESYNC_AUTO_TUNNEL", default_value_t = false)]
    auto_tunnel: bool,

    /// Abre o navegador automaticamente assim que a porta estiver escutando
    #[arg(long, env = "CINESYNC_OPEN_BROWSER", default_value_t = false)]
    open_browser: bool,

    /// Pasta externa opcional contendo o build WebAssembly (por padrão usa o WASM embutido no .exe)
    #[arg(long, env = "CINESYNC_DIST_DIR")]
    dist_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() {
    sync_server::remote_media::ensure_tls_provider();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let lan_ips = detect_lan_ips();
    let ffmpeg_available = detect_ffmpeg_available();
    let media_dir = args.media_dir.unwrap_or_else(default_media_dir);

    let dist_dir = if let Some(ref custom) = args.dist_dir {
        if custom.is_dir() {
            Some(custom.clone())
        } else {
            tracing::warn!(
                "Diretório '{}' não encontrado; usando frontend WebAssembly embutido.",
                custom.display()
            );
            None
        }
    } else if embedded_dist::HAS_EMBEDDED_DIST {
        // Prefer embedded WASM so the standalone executable always works from any folder!
        None
    } else {
        let local = PathBuf::from("dist");
        if local.is_dir() {
            Some(local)
        } else {
            let alt = PathBuf::from("../../dist");
            if alt.is_dir() { Some(alt) } else { None }
        }
    };

    let frontend_label = match (&dist_dir, embedded_dist::HAS_EMBEDDED_DIST) {
        (Some(p), _) => format!("Pasta externa ({})", p.display()),
        (None, true) => "EMBUTIDO NO EXECUTAVEL (portatil)".into(),
        (None, false) => "NAO ENCONTRADO (execute trunk build --release)".into(),
    };

    // Bind TCP port gracefully: if requested port is already occupied, try up to +10 ports!
    let mut actual_port = args.port;
    let mut bound_listener = None;
    for offset in 0..=10u16 {
        let candidate = args.port.saturating_add(offset);
        let addr: SocketAddr = match format!("{}:{}", args.host, candidate).parse() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("ERRO: Endereço {}:{} inválido: {}", args.host, candidate, e);
                std::process::exit(1);
            }
        };
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                actual_port = candidate;
                bound_listener = Some(l);
                if offset > 0 {
                    println!(
                        "  [Aviso] Porta {} já estava em uso; usando automaticamente a porta {}.",
                        args.port, actual_port
                    );
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(e) => {
                eprintln!("ERRO: Falha ao abrir porta TCP {}: {}", addr, e);
                std::process::exit(1);
            }
        }
    }

    let listener = match bound_listener {
        Some(l) => l,
        None => {
            eprintln!(
                "ERRO: Nenhuma porta livre encontrada entre {} e {}. Feche outras instâncias do CineSync e tente novamente.",
                args.port,
                args.port.saturating_add(10)
            );
            std::process::exit(1);
        }
    };

    let state = AppState::new(
        actual_port,
        lan_ips.clone(),
        args.public_url.clone(),
        media_dir.clone(),
        ffmpeg_available,
    );

    let tunnel_auto = state.tunnel.clone();
    let app = build_router(state, dist_dir);

    let cf_info = match tunnel_auto.cloudflared_path() {
        Some(p) => format!("DISPONÍVEL ({})", p.display()),
        None => "fallback via SSH (localhost.run)".into(),
    };

    println!("\n======================================================================");
    println!("  CineSync WASM — Cinema Sincronizado Local (Rust + WebAssembly)");
    println!("======================================================================");
    println!("  Host (este PC) : http://127.0.0.1:{}", actual_port);
    for ip in &lan_ips {
        println!("  Rede Local LAN : http://{}:{}", ip, actual_port);
    }
    if let Some(ref pub_url) = args.public_url {
        println!("  URL Pública    : {}", pub_url);
    }
    println!("  Frontend WASM  : {}", frontend_label);
    println!("  Pasta de Mídia : {}", media_dir.display());
    println!("  Túnel Público  : {}", cf_info);
    let ff_info = match (find_ffmpeg_binary(), find_ffprobe_binary()) {
        (Some(ff), Some(_)) => format!(
            "DISPONÍVEL ({}) — HLS universal, Firefox/iOS/TV e Multi-Áudio ativos",
            ff.display()
        ),
        (Some(ff), None) => format!("DISPONÍVEL ({}) — sem ffprobe", ff.display()),
        (None, _) => "não encontrado (modo direto HTTP Range — execute Iniciar_Servidor.bat para baixar)".into(),
    };
    println!("  FFmpeg / HLS   : {}", ff_info);
    println!("----------------------------------------------------------------------");
    println!("  Mantenha esta janela aberta enquanto assiste (Ctrl+C para encerrar).");
    println!("  Para amigos fora da sua rede Wi-Fi: clique em 'Link de Convite' na sala.");
    println!("======================================================================\n");

    if args.open_browser {
        let open_url = format!("http://127.0.0.1:{}", actual_port);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(350)).await;
            open_url_in_browser(&open_url);
        });
    }

    if args.auto_tunnel {
        let port = actual_port;
        tokio::spawn(async move {
            println!("  [Túnel] Abrindo link público automático...");
            match tunnel_auto.start(port, None).await {
                Ok(st) => {
                    if let Some(url) = st.public_url {
                        println!("  [Túnel] LINK PÚBLICO ATIVO ({}): {}", st.provider.unwrap_or_default(), url);
                    }
                }
                Err(e) => {
                    eprintln!("  [Túnel] Falha ao abrir túnel automático: {}", e);
                }
            }
        });
    }

    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    {
        eprintln!("ERRO no servidor HTTP: {}", e);
        std::process::exit(1);
    }
}

fn open_url_in_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
}
