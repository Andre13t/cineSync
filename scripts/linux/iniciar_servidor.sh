#!/usr/bin/env bash
set -euo pipefail

# Entra na pasta do script com seguranca (funciona mesmo com espacos no caminho)
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$DIR"

PORT="${CINESYNC_PORT:-3000}"

if [ ! -x "$DIR/cinesync" ]; then
  chmod +x "$DIR/cinesync" 2>/dev/null || true
fi

# Verifica se cloudflared existe na pasta ou no PATH; se faltar, baixa automaticamente (portatil, sem sudo)
if [[ "${1:-}" != "--help" && "${1:-}" != "-h" ]]; then
  if [ ! -f "$DIR/cloudflared" ] && ! command -v cloudflared >/dev/null 2>&1; then
    echo "cloudflared nao encontrado. Baixando executavel portatil oficial para habilitar Link Publico..."
    CF_URL="https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64"
    if command -v curl >/dev/null 2>&1; then
      curl -fsSL "$CF_URL" -o "$DIR/cloudflared" || echo "Aviso: nao foi possivel baixar cloudflared (modo Wi-Fi/SSH continuara funcionando)."
    elif command -v wget >/dev/null 2>&1; then
      wget -q "$CF_URL" -O "$DIR/cloudflared" || echo "Aviso: nao foi possivel baixar cloudflared (modo Wi-Fi/SSH continuara funcionando)."
    else
      echo "Aviso: curl/wget nao encontrados para baixar cloudflared (modo Wi-Fi/SSH continuara funcionando)."
    fi
  fi
fi

if [ -f "$DIR/cloudflared" ] && [ ! -x "$DIR/cloudflared" ]; then
  chmod +x "$DIR/cloudflared" 2>/dev/null || true
fi

echo "Iniciando CineSync WASM em http://127.0.0.1:${PORT} ..."
echo "(Mantenha este terminal aberto enquanto assiste. Pressione Ctrl+C para encerrar.)"
echo ""

# Abre o navegador automaticamente se houver ambiente grafico disponivel
if [[ "${1:-}" != "--help" && "${1:-}" != "-h" ]]; then
  if command -v xdg-open >/dev/null 2>&1; then
    (sleep 1.2 && xdg-open "http://127.0.0.1:${PORT}" >/dev/null 2>&1 || true) &
  fi
fi

exec "$DIR/cinesync" --port "$PORT" "$@"
