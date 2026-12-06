use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use sync_server::network::{default_media_dir, detect_ffmpeg_available, detect_lan_ips};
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

    let state = AppState::new(
        args.port,
        lan_ips.clone(),
        args.public_url.clone(),
        media_dir.clone(),
        ffmpeg_available,
    );

    let tunnel_auto = state.tunnel.clone();
    let app = build_router(state, dist_dir);
    let addr: SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .expect("Endereço host:porta inválido");

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("Falha ao abrir porta TCP");

    let cf_info = match tunnel_auto.cloudflared_path() {
        Some(p) => format!("DISPONÍVEL ({})", p.display()),
        None => "fallback via SSH (localhost.run)".into(),
    };

    println!("\n======================================================================");
    println!("  CineSync WASM — Cinema Sincronizado Local (Rust + WebAssembly)");
    println!("======================================================================");
    println!("  Host (este PC) : http://127.0.0.1:{}", args.port);
    for ip in &lan_ips {
        println!("  Rede Local LAN : http://{}:{}", ip, args.port);
    }
    if let Some(ref pub_url) = args.public_url {
        println!("  URL Pública    : {}", pub_url);
    }
    println!("  Frontend WASM  : {}", frontend_label);
    println!("  Pasta de Mídia : {}", media_dir.display());
    println!("  Túnel Público  : {}", cf_info);
    println!(
        "  FFmpeg Remux   : {}",
        if ffmpeg_available {
            "DISPONÍVEL (suporte extra a AC-3/DTS/Firefox)"
        } else {
            "não encontrado no PATH (modo direto HTTP Range ativo)"
        }
    );
    println!("----------------------------------------------------------------------");
    println!("  Para amigos fora da sua rede Wi-Fi:");
    println!("    Clique em '🌐 Link Público' dentro da sala (automático em 1 clique!)");
    println!("    ou inicie com: .\\start.ps1 -SkipWasmBuild -Tunnel");
    println!("======================================================================\n");

    if args.auto_tunnel {
        let port = args.port;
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

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("Erro no servidor HTTP");
}
