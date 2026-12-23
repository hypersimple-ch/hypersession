# ADR-0002: Browser Realtime Voice + Persistent Local Control Plane

## Status
Accepted (Updated for ElevenLabs Realtime Conversations API + OpenAI Realtime option)

## Context
Hypersession needs low-latency, natural hands-free voice (VAD, barge-in, mute, Spacebar PTT while muted) combined with persistent orchestration state that survives browser reloads and coordinates multiple concurrent Workers.

We support two selectable voice backends:
1. **ElevenLabs Realtime Conversations** (default): OpenAI Realtime-compatible speech-to-speech API (`POST /v1/convai/realtime/client_secrets` + `wss://api.elevenlabs.io/v1/convai/realtime`, models `eleven_realtime_v1_max` / `eleven_realtime_v1_mini`, 24kHz PCM16 audio).
2. **OpenAI Realtime** (option): direct browser WebRTC (`POST /v1/realtime/client_secrets` + `POST /v1/realtime/calls`).

## Decision
1. **Browser-direct realtime voice** with selectable provider (`VOICE_PROVIDER=elevenlabs|openai`, switchable in the UI HUD):
   - **ElevenLabs Realtime Conversations**: the local server mints a short-lived ephemeral client secret via `POST /v1/convai/realtime/client_secrets` with the Orchestrator instructions, 11 function tool schemas, semantic VAD, and audio config (`audio/pcm` 24kHz). The browser connects directly to `wss://api.elevenlabs.io/v1/convai/realtime` using the OpenAI-compatible subprotocol (`["realtime", "openai-insecure-api-key.<secret>"]`) and streams 24kHz PCM16 audio via Web Audio API.
   - **OpenAI Realtime**: the local server mints an ephemeral client secret via `POST /v1/realtime/client_secrets` and the browser establishes a WebRTC `RTCPeerConnection` with data channel `oai-events`.
   - Both providers speak the exact same OpenAI Realtime JSON event protocol for function tool calls (`response.function_call_arguments.done` → `conversation.item.create` + `response.create`), silent context injection (`conversation.item.create` without `response.create`), and Turn Boundary detection (`response.done` without tool calls).
2. **Persistent local Bun + SQLite control plane (`apps/server`)**:
   - Holds the single persistent Paseo sidecar connection, SQLite state (Workers, Focus, Attention Queue, summaries), backend Turn Summarizer, and Orchestrator tool execution.
   - Exposes `POST /api/voice/session` (`{ provider }`), REST endpoints, and `/ws` for the browser shell.
   - Browser reloads reconnect to `/ws` without losing Worker state, Focus, or Attention Queue items.

## Consequences
- No separate ElevenLabs dashboard agent setup or manual tool manifest syncing is required: instructions and all 11 Orchestrator tools are sent dynamically per session when minting the client secret.
- ElevenLabs Realtime runs over WebSocket (not WebRTC), so the browser handles 24kHz PCM16 mic capture, queued audio playback, and barge-in interruption on `input_audio_buffer.speech_started`.
- Switching between `elevenlabs` and `openai` is a single dropdown/env toggle with zero Orchestrator tool duplication.
