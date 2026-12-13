#!/usr/bin/env bash
set -euo pipefail

# Entra na pasta do script com seguranca (funciona mesmo com espacos no caminho)
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$DIR"

if [ ! -x "$DIR/cinesync" ]; then
  chmod +x "$DIR/cinesync" 2>/dev/null || true
fi

if [[ "${1:-}" == "--help" || "${1:-}" == "-h" ]]; then
  exec "$DIR/cinesync" "$@"
fi

# Verifica se cloudflared existe na pasta ou no PATH; se faltar, baixa automaticamente (portatil, sem sudo)
if [ ! -f "$DIR/cloudflared" ] && ! command -v cloudflared >/dev/null 2>&1; then
  echo "cloudflared nao encontrado. Baixando executavel portatil oficial para habilitar Link Publico..."
  CF_URL="https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$CF_URL" -o "$DIR/cloudflared" || echo "Aviso: nao foi possivel baixar cloudflared - modo Wi-Fi/SSH continuara funcionando."
  elif command -v wget >/dev/null 2>&1; then
    wget -q "$CF_URL" -O "$DIR/cloudflared" || echo "Aviso: nao foi possivel baixar cloudflared - modo Wi-Fi/SSH continuara funcionando."
  else
    echo "Aviso: curl/wget nao encontrados para baixar cloudflared - modo Wi-Fi/SSH continuara funcionando."
  fi
fi

if [ -f "$DIR/cloudflared" ] && [ ! -x "$DIR/cloudflared" ]; then
  chmod +x "$DIR/cloudflared" 2>/dev/null || true
fi

# Verifica se ffmpeg e ffprobe existem na pasta ou no PATH; se faltar, baixa build estatico portatil (sem sudo)
if [ -z "${CINESYNC_SKIP_FFMPEG_DL:-}" ]; then
  HAS_FFMPEG=0
  if [ -x "$DIR/ffmpeg" ] && [ -x "$DIR/ffprobe" ]; then
    HAS_FFMPEG=1
  elif command -v ffmpeg >/dev/null 2>&1 && command -v ffprobe >/dev/null 2>&1; then
    HAS_FFMPEG=1
  fi

  if [ "$HAS_FFMPEG" -eq 0 ]; then
    echo "======================================================================"
    echo " [Compatibilidade Universal] FFmpeg / FFprobe nao encontrado."
    echo " Baixando versao estatica portatil (~62 MB, apenas na 1a execucao)"
    echo " para habilitar:"
    echo "  - Suporte a .mkv em Firefox, iOS/Safari, Brave, Linux e Smart TVs"
    echo "  - Troca de canal de audio (Portugues/Ingles/etc) e legendas embutidas"
    echo "======================================================================"
    FF_URL="https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-linux64-gpl.tar.xz"
    TMP_TAR="$(mktemp -t cinesync_ffmpeg.XXXXXX.tar.xz)"
    DL_OK=0
    if command -v curl >/dev/null 2>&1; then
      curl -fsSL "$FF_URL" -o "$TMP_TAR" && DL_OK=1 || DL_OK=0
    elif command -v wget >/dev/null 2>&1; then
      wget -q "$FF_URL" -O "$TMP_TAR" && DL_OK=1 || DL_OK=0
    fi
    if [ "$DL_OK" -eq 1 ] && command -v tar >/dev/null 2>&1; then
      TMP_DIR="$(mktemp -d -t cinesync_ffmpeg_ext.XXXXXX)"
      if tar -xJf "$TMP_TAR" -C "$TMP_DIR" --wildcards '*/bin/ffmpeg' '*/bin/ffprobe' 2>/dev/null; then
        find "$TMP_DIR" -type f \( -name ffmpeg -o -name ffprobe \) -exec cp -f {} "$DIR/" \;
        chmod +x "$DIR/ffmpeg" "$DIR/ffprobe" 2>/dev/null || true
        echo "FFmpeg e FFprobe portateis instalados com sucesso!"
      else
        echo "Aviso: falha ao extrair FFmpeg - modo direto HTTP Range continuara funcionando."
      fi
      rm -rf "$TMP_DIR"
    else
      echo "Aviso: nao foi possivel baixar o FFmpeg agora - modo direto HTTP Range continuara funcionando."
    fi
    rm -f "$TMP_TAR"
    echo ""
  fi
fi

echo "Iniciando CineSync WASM..."
echo "Mantenha este terminal aberto enquanto assiste. Pressione Ctrl+C para encerrar."
echo ""

if [ -n "${CINESYNC_NO_BROWSER:-}" ]; then
  exec "$DIR/cinesync" "$@"
else
  exec "$DIR/cinesync" --open-browser "$@"
fi
