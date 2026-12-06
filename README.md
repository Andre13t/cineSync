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

### Precisa instalar o `cloudflared` para gerar o Link de Convite?

**Não precisa instalar nada no seu computador!**

- **Se você baixou o pacote pronto na aba Releases** (`CineSync-Windows-x64.zip` ou `CineSync-Linux-x64.tar.gz`): o executável portátil oficial do `cloudflared` **já vem dentro da pasta** ao lado do `cinesync` — é só clicar em `Link de Convite`.
- **Se você baixou só o executável + script (`.bat` / `.sh`) ou clonou o repositório**: na primeira execução, o próprio script **verifica automaticamente** se o `cloudflared` existe na pasta (ou no PATH) e, se faltar, baixa a versão portátil oficial direto do GitHub da Cloudflare para dentro da pasta do CineSync (sem precisar de permissão de administrador nem alterar o sistema).
- **Mesma rede Wi-Fi (LAN) ou sem `cloudflared`**: para assistir na mesma rede local o `cloudflared` nem é necessário; além disso, se o download falhar, o servidor possui fallback automático via túnel `ssh` (`localhost.run`).
- **Segurança do link temporário**: o túnel HTTPS gerado (`https://....trycloudflare.com`) é temporário e **só existe enquanto a janela do servidor estiver aberta** — ao fechar o terminal (`Ctrl+C`), o link para de funcionar imediatamente.

### Como os convidados entram

1. Abra o link recebido no Chrome, Edge ou Firefox.
2. Digite um apelido e clique em **Entrar na Sala**.
3. Opcional: clique em **Abrir Player ↗** para assistir em uma aba limpa apenas com o player.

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
