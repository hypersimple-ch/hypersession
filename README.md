# hypersession

Voice-first coordination layer for steering multiple concurrent coding-agent Workers through a single spoken conversation, built as a sidecar on top of [Paseo](https://github.com/getpaseo/paseo) with selectable realtime voice backends (**ElevenLabs Realtime Conversations** and **OpenAI Realtime**).

- Domain vocabulary: [GLOSSARY.md](./GLOSSARY.md)
- Architecture decisions: [docs/adr/](./docs/adr/)

## Workspace Layout

- `packages/shared` — Shared domain types (`Worker`, `AttentionItem`, `TurnBoundaryDecision`, `VoiceProvider`, WS/HTTP protocol, Paseo deep-link URL builder).
- `apps/server` — Persistent local Bun + SQLite server: Paseo sidecar (`@getpaseo/client`), backend LLM turn summarizer, Attention Queue + Turn Boundary coordinator, dual voice session minting (ElevenLabs Realtime `POST /v1/convai/realtime/client_secrets` + OpenAI Realtime `POST /v1/realtime/client_secrets`), Orchestrator tool executor, HTTP + `/ws` control plane.
- `apps/web` — React + Vite web shell: browser realtime voice HUD (ElevenLabs Realtime WebSocket + 24kHz PCM16 audio & OpenAI Realtime WebRTC, VAD + Mute + Spacebar PTT), Worker & Attention Queue sidebar, and embedded Paseo Web UI `<iframe>` driven by Focus URLs (`/h/<serverId>/agent/<agentId>`).

## Quickstart

1. Install dependencies:
   ```bash
   bun install
   ```
2. Copy `.env.example` to `.env` and configure your voice provider:
   - **ElevenLabs Realtime Conversations (default):** set `VOICE_PROVIDER=elevenlabs` and `ELEVENLABS_API_KEY` (model defaults to `eleven_realtime_v1_max`, voice `brian`). No dashboard agent setup required — instructions and all 11 Orchestrator tools are sent when minting the ephemeral client secret.
   - **OpenAI Realtime (option):** set `VOICE_PROVIDER=openai` (or switch in the HUD dropdown) and `OPENAI_API_KEY`.
3. Start your local Paseo daemon (default `http://127.0.0.1:6767`) with `omp` enabled.
4. Run server + web shell in dev mode:
   ```bash
   bun run dev
   ```
   - Web shell: `http://127.0.0.1:5173`
   - Control-plane server: `http://127.0.0.1:4310`

## Checks

```bash
bun run check   # typecheck all workspaces + run unit/integration tests
bun run build   # production Vite bundle for apps/web
```
