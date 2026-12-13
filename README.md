# CineSync WASM

> **Assista arquivos `.mkv`, `.mp4`, `.mpk`, legendas `.srt`, vídeos do YouTube e links do Google Drive juntos pelo navegador em sincronia real — feito para chamadas de voz sem spoilers.**

🌐 **Página de apresentação e guia visual (GitHub Pages):** [`docs/index.html`](docs/index.html)

---

## Qual é a ideia?

Assistir a um filme ou vídeo com amigos em chamada de voz (Discord, WhatsApp, Meet) normalmente sofre com dois problemas:
- **Compartilhar tela** derruba a qualidade, gera travamentos e comprime o áudio.
- **Dar "1, 2, 3, play!"** sempre deixa alguém segundos adiantado dando spoiler da cena ou com o som do fone Bluetooth atrasado.

O **CineSync WASM** transforma o seu próprio PC em um servidor local leve escrito em **Rust + WebAssembly**:
- **Qualidade original** (streaming direto do seu PC, modo arquivo local com zero banda, YouTube oficial ou proxy do Google Drive).
- **Sincronia em milissegundos**: relógio estilo NTP, pré-buffer configurável (padrão **15s** carregados em todos antes do Play), download contínuo em 2º plano e controlador PLL suave que ajusta micro-desvios sem engasgos no áudio.
- **Laboratório para Chamada de Áudio**: compensação individual para fone Bluetooth/TV (`-500ms` a `+500ms`), pulso audiovisual Bip + Flash, detector acústico de palma/voz via microfone em WASM e teste de reação sincronizada.
- **Compatibilidade Universal (Desktop, Celular e Smart TV)**: funciona em **Chrome, Firefox, Brave, Linux, Android, iOS/Safari** e **Smart TVs modernas (2020+)** via streaming adaptativo **HLS fMP4 + AAC** (`hls.js` embutido offline + HLS nativo) e **Modo TV (`/tv`)** com baixo consumo de RAM e controle remoto.
- **Multi-Áudio e Legendas Sincronizadas**: o **Host escolhe o canal de áudio** (ex.: Português, Inglês, Japonês) para a sala inteira; **cada participante liga/desliga ou escolhe sua legenda** (embutida no `.mkv` ou `.srt`/`.vtt`/`.ass` externa) individualmente, e o **Host pode sincronizar o tempo da legenda** (`-2s` a `+2s`) em tempo real para todos.
- **Modo Streamer (Twitch / YouTube Live)**: o Streamer cria a sala sem overlay intrusivo no OBS, dispara o sinal e fala *"JÁ!"* ou *"BOTÃO!"* na live; os viewers clicam em 1 botão ao ouvir na transmissão e **todos os viewers ficam sincronizados entre si e com a reação do Streamer** (com linha do tempo atrasada: se o Streamer pausar ou avançar, os viewers pausam/avançam exatamente após o delay da live). O Streamer também pode **autorizar outra pessoa da sala para enviar ou streamar o vídeo**, e qualquer participante tem sempre a opção de **baixar o arquivo 1 vez** (`↓ Baixar 1x` ou pré-carregamento 100% em buffer local).
- **Modo Player limpo em nova aba**: abra apenas o vídeo em tela cheia com Play/Pause, Legendas, Volume e Tela inteira.
- **Convidados não instalam nada**: basta abrir o link no navegador.

---

## Como usar (para quem não sabe programar)

Apenas a pessoa que vai criar a sala (**Host**) baixa o executável. Os amigos (**Convidados**) só clicam no link.

### No Windows (Modo Host)

1. Baixe o arquivo **`CineSync-Windows-x64.zip`** na aba **Releases** aqui do GitHub (ou use a pasta `release_app/`).
2. Extraia o arquivo ZIP em qualquer pasta do seu PC.
3. Dê **duplo clique** em um dos scripts:
   - **`Iniciar_Com_Link_Publico.bat`** — para convidar amigos **fora do seu Wi-Fi** (abre o túnel HTTPS automaticamente).
   - **`Iniciar_Servidor.bat`** — para assistir com pessoas no **mesmo Wi-Fi / rede local**.
4. Mantenha a janela do terminal aberta. Seu navegador vai abrir automaticamente em `http://127.0.0.1:3000`.
5. Digite seu apelido, clique em **Criar Sala** e depois em **Link de Convite** no canto superior direito para copiar e mandar no Discord/WhatsApp.

### No Linux (Modo Host — x86_64)

1. Baixe **`CineSync-Linux-x64.tar.gz`** na aba **Releases** (ou use a pasta `release_linux/`).
2. Extraia o pacote e dê permissão de execução uma única vez:
   ```bash
   chmod +x cinesync cloudflared iniciar_servidor.sh iniciar_com_link_publico.sh
   ```
3. Inicie o servidor:
   ```bash
   ./iniciar_com_link_publico.sh   # para amigos pela internet
   # ou
   ./iniciar_servidor.sh           # para rede local (Wi-Fi)
   ```
4. O executável `cinesync` é **100% estático (`musl`)** e já tem o frontend WebAssembly embutido — funciona em Ubuntu, Debian, Arch, Fedora, Mint e SteamOS sem instalar dependências extras.

### Precisa instalar `cloudflared` ou `ffmpeg` no computador?

**Não precisa instalar nada no seu computador!**

- **`cloudflared` (Link de Convite externo)**: já vem incluso nos pacotes prontos (`CineSync-Windows-x64.zip` / `CineSync-Linux-x64.tar.gz`), e se faltar o script `.bat`/`.sh` baixa automaticamente a versão portátil oficial (com fallback via `ssh`).
- **`ffmpeg` + `ffprobe` portáteis (Compatibilidade Universal)**: na primeira execução, os scripts `Iniciar_Servidor.bat` / `iniciar_servidor.sh` exibem um aviso e **baixam automaticamente** os executáveis portáteis `ffmpeg` e `ffprobe` para a própria pasta do CineSync (sem alterar o sistema). Eles habilitam:
  - Reprodução de `.mkv` no **Firefox, iOS/Safari, Brave, Linux e Smart TVs** (via remux HLS fMP4 com mínimo uso de CPU);
  - **Troca de canal de áudio** pelo Host (filmes dublados/dual-audio) e **extração automática de legendas embutidas** em `.mkv`/`.mp4`.
  - Caso o download seja ignorado ou falhe, o modo direto HTTP Range continua funcionando normalmente para `.mp4` e Chrome/Edge/Brave.
- **Segurança do link temporário**: o túnel HTTPS gerado (`https://....trycloudflare.com`) é temporário e **só existe enquanto a janela do servidor estiver aberta** — ao fechar o terminal (`Ctrl+C`), o link para de funcionar imediatamente.

### Como os convidados entram (PC, Celular ou Smart TV)

1. **PC ou Celular (Android / iOS)**: abra o link recebido no Chrome, Firefox, Brave ou Safari, digite um apelido e clique em **Entrar na Sala**.
2. **Smart TV pelo navegador** *(Android TV, Fire TV, Samsung Tizen 5.5+, LG webOS 5+, Xbox)*: abra `http://<IP-DO-HOST>:3000/tv` (ou `<link-publico>/tv`) para entrar pelo **Modo TV** com seleção por controle remoto, baixo uso de memória e compensação rápida de atraso de áudio da TV.
3. Opcional no PC: clique em **Abrir Player ↗** para assistir em uma aba limpa apenas com o player.

### Formas de carregar um filme/vídeo (como Host)

- **Disco Local**: navegue nas pastas do seu PC e abra arquivos `.mkv`, `.mp4`, `.mpk`, `.webm` de vários GB sem precisar fazer upload (legendas `.srt`/`.vtt` com o mesmo nome são detectadas automaticamente).
- **YouTube / Drive / URL**: cole qualquer link do YouTube ou de um arquivo público do Google Drive (*"Qualquer pessoa com o link"*).
- **Arquivo Local (0 Banda)**: se todos já tiverem o mesmo arquivo no PC, cada um seleciona sua cópia local (validada por hash em WASM) com zero uso de internet.
- **Calibração**: padrão audiovisual 60fps + Bip 1kHz gerado em WebAssembly para testar a sincronia na chamada antes do filme.

---

## Aviso de Open Source e Uso Não Comercial

> **Este projeto é Open Source, gratuito e destinado exclusivamente para uso pessoal, educacional, testes e colaboração da comunidade.**
>
> - **Permitido:** usar gratuitamente com amigos, estudar o código-fonte, modificar, abrir Issues e contribuir com Pull Requests.
> - **Não permitido:** venda, comercialização, hospedagem paga (SaaS) ou qualquer exploração comercial sem autorização prévia do autor. Veja os detalhes completos em [`LICENSE`](LICENSE).
> - **Mídia de terceiros:** o CineSync WASM é apenas uma ferramenta local de sincronização. Ele não hospeda, indexa nem distribui filmes ou vídeos; cada usuário é responsável pelos arquivos e links que reproduz.

---

## Para desenvolvedores e contribuidores

Veja [`CONTRIBUTING.md`](CONTRIBUTING.md) para detalhes. Resumo rápido:

- [`crates/sync-core`](crates/sync-core): relógio NTP/PTP, controlador PLL 3-zonas, parser EBML/MP4/SRT/YouTube/Drive e análise acústica de reação.
- [`crates/sync-server`](crates/sync-server): servidor local Axum + Tokio + WebSockets, proxy HTTP Range (blocos de 2 MiB), túnel Cloudflare/SSH e embutimento do frontend via `build.rs`.
- [`crates/sync-wasm`](crates/sync-wasm): frontend minimalista monocromático em Rust compilado para WebAssembly (`trunk` + `wasm-bindgen`).

```bash
# Rodar todos os testes automatizados
cargo test -p sync-core -p sync-server

# Empacotar executável Windows + Linux localmente (Windows PowerShell)
.\Empacotar_Release.bat
```

### Publicar a página explicativa no GitHub Pages
Depois de subir este repositório para o GitHub, vá em **Settings → Pages → Source: Deploy from a branch → Branch `main` / pasta `/docs`** para publicar automaticamente [`docs/index.html`](docs/index.html) como site do projeto.
