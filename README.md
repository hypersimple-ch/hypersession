# hypersession

Voice-first coordination layer for steering multiple concurrent coding-agent Workers through a single spoken conversation, built as a sidecar on top of [Paseo](https://github.com/getpaseo/paseo) with selectable realtime voice backends (**ElevenLabs Realtime Conversations** and **OpenAI Realtime**).

- Domain vocabulary: [GLOSSARY.md](./GLOSSARY.md)
- Architecture decisions: [docs/adr/](./docs/adr/)

## Workspace Layout

- `packages/shared` — Shared domain types (`Worker`, `AttentionItem`, `TurnBoundaryDecision`, `VoiceProvider`, WS/HTTP protocol, Paseo deep-link URL builder).
- `apps/server` — Persistent local Bun + SQLite server: Paseo sidecar (`@getpaseo/client`), backend LLM turn summarizer, Attention Queue + Turn Boundary coordinator, dual voice session minting (ElevenLabs Realtime `POST /v1/convai/realtime/client_secrets` + OpenAI Realtime `POST /v1/realtime/client_secrets`), Orchestrator tool executor, HTTP + `/ws` control plane, and built web-client static serving.
- `apps/web` — React + Vite web shell: browser realtime voice HUD (ElevenLabs Realtime WebSocket + 24kHz PCM16 audio & OpenAI Realtime WebRTC, VAD + Mute + Spacebar PTT), Worker & Attention Queue sidebar, and embedded Paseo Web UI `<iframe>` driven by Focus URLs.
- `scripts/launch.ts` — Unified launcher for starting the full Hypersession program (server + web client) with readiness checks, status output, and clean shutdown.

## Prerequisites

- **Bun** (`>= 1.3`)
- **Paseo daemon** running locally or remotely (default `http://127.0.0.1:6767`) with `omp` enabled. Hypersession can still start before Paseo is up; it reports `Paseo: disconnected` on startup and automatically reconnects every 5 seconds.
- **Voice provider API key** in `.env`: `ELEVENLABS_API_KEY` (default) and/or `OPENAI_API_KEY`.

## First-Time Setup

1. Install dependencies from the repository root:
   ```bash
   bun install
   ```
2. Create `.env` from the template and configure your keys:
   ```bash
   cp .env.example .env
   ```
   - **ElevenLabs Realtime Conversations (default):** set `VOICE_PROVIDER=elevenlabs` and `ELEVENLABS_API_KEY` (model defaults to `eleven_realtime_v1_max`, voice `brian`). No dashboard agent setup required — instructions and all 11 Orchestrator tools are sent when minting the ephemeral client secret.
   - **OpenAI Realtime (optional):** set `VOICE_PROVIDER=openai` (or switch in the HUD dropdown) and `OPENAI_API_KEY`.
   - **Paseo & projects:** adjust `PASEO_URL` (default `http://127.0.0.1:6767`), `PASEO_PASSWORD` (if set), `PASEO_DEFAULT_PROVIDER` (default `omp`), and `PROJECT_ROOTS` (comma-separated directories scanned for git repos, default `~/Codes`).

## Launching Hypersession

### 1. Standard launch (recommended — single URL)

```bash
bun start
```

What this single command does:
1. Loads `.env` from the repository root and verifies workspace dependencies are installed.
2. Automatically builds `apps/web` into `apps/web/dist` if the bundle is missing or if any file in `apps/web` or `packages/shared` changed since the last build.
3. Starts `@hypersession/server`, which serves both the control-plane API/WebSocket (`/api/*`, `/ws`) and the web client UI on a single origin: **`http://127.0.0.1:4310`** (or your configured `HOST`:`PORT`).
4. Waits for `/api/health`, prints the active Web UI URL, Paseo daemon connection status, and voice provider status.
5. Pressing `Ctrl+C` (or sending `SIGTERM`) stops the server cleanly.

To also open the web client automatically in your default browser:

```bash
bun start -- --open
```

### 2. Development mode (hot reload for server + web client)

```bash
bun run dev
```

What this single command does:
1. Starts `@hypersession/server` in watch mode (`bun --watch`) on `http://127.0.0.1:4310` and waits until `/api/health` responds.
2. Starts `@hypersession/web` (Vite dev server with HMR) on **`http://127.0.0.1:5173`** (`WEB_HOST`:`WEB_PORT`), automatically proxying `/api` and `/ws` to the configured server `HOST`:`PORT`.
3. Streams prefixed `[server]` and `[web]` logs in one terminal. If either process exits unexpectedly, the other is stopped automatically; `Ctrl+C` shuts down both cleanly.

### 3. Direct script & optional global CLI

The launcher script is directly executable from anywhere:

```bash
./scripts/launch.ts
./scripts/launch.ts --dev --open
```

To install a global `hypersession` command on your `PATH` (usable from any directory):

```bash
bun link
hypersession            # unified launch (server + web client)
hypersession --open     # launch and open browser
hypersession --dev      # dev mode (server watch + Vite HMR)
```

### Launcher Options

Pass options directly to `./scripts/launch.ts` / `hypersession`, or after `--` with `bun start -- <options>` / `bun run dev -- <options>`:

| Option | Description |
| --- | --- |
| `--dev` | Run server (`bun --watch`) + Vite HMR dev server instead of the unified built server |
| `--open` | Open the web UI URL in the default browser once ready |
| `--host <host>` | Override server `HOST` (e.g. `0.0.0.0` for LAN access; default `127.0.0.1`) |
| `--port <port>` | Override server `PORT` (default `4310`) |
| `--web-host <host>` | Override Vite `WEB_HOST` in `--dev` mode (default `127.0.0.1`) |
| `--web-port <port>` | Override Vite `WEB_PORT` in `--dev` mode (default `5173`) |
| `--rebuild` | Force rebuilding `apps/web` before starting in unified mode |
| `--no-build` | Skip building `apps/web` in unified mode (fails if `apps/web/dist/index.html` is missing) |
| `-h`, `--help` | Show launcher usage |

Examples:

```bash
bun start -- --port 4320 --open
bun start -- --host 0.0.0.0
bun run dev -- --port 4320 --web-port 5174
```

### Key Environment Variables (`.env`)

| Variable | Default | Purpose |
| --- | --- | --- |
| `HOST` | `127.0.0.1` | Control-plane server bind address |
| `PORT` | `4310` | Control-plane server port (also serves the web UI in `bun start`) |
| `WEB_HOST` | `127.0.0.1` | Vite dev server bind address (`--dev` mode only) |
| `WEB_PORT` | `5173` | Vite dev server port (`--dev` mode only) |
| `DB_PATH` | `./data/hypersession.db` | SQLite state database path |
| `VOICE_PROVIDER` | `elevenlabs` | Default realtime voice backend (`elevenlabs` or `openai`) |
| `ELEVENLABS_API_KEY` | — | API key for ElevenLabs Realtime Conversations |
| `OPENAI_API_KEY` | — | API key for OpenAI Realtime (and fallback for backend Turn Summarizer) |
| `PASEO_URL` | `http://127.0.0.1:6767` | Target Paseo daemon HTTP URL |
| `PASEO_PASSWORD` | — | Optional Paseo daemon password |
| `PASEO_DEFAULT_PROVIDER` | `omp` | Default Paseo provider for new Workers |
| `PROJECT_ROOTS` | `~/Codes` | Comma-separated roots scanned for git repositories |

### Running Components Separately (Debugging)

```bash
bun run dev:server   # server only (watch mode)
bun run dev:web      # Vite web client only (expects server on HOST:PORT)
bun run build        # build apps/web production bundle into apps/web/dist
```

## Checks

```bash
bun run check       # typecheck all workspaces + scripts, then run all tests
bun run typecheck   # TypeScript typecheck only
bun test            # unit & integration tests
bun run build       # production Vite bundle for apps/web
```
