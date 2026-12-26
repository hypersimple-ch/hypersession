# hypersession

Single-process Rust voice-first coordinator for steering multiple concurrent coding-agent Agents (`agy` and `omp`) running natively in **Kitty** terminals, with selectable realtime voice backends (**ElevenLabs Realtime Conversations**, **OpenAI Realtime**, and **Gemini Live (`gemini-live-1`)**), embedded pure-Rust acoustic echo cancellation (`aec3`), SQLite state, a `ratatui` Command-Center TUI, and a Unix control socket for instant global hotkeys.

- Domain vocabulary: [GLOSSARY.md](./GLOSSARY.md)
- Architecture decisions: [docs/adr/](./docs/adr/)

## Workspace Layout

- `crates/core` — Domain types, `.env`/environment `AppConfig`, SQLite WAL `Store`, project discovery, Attention Queue & Turn Boundary rules, and backend `TurnSummarizer`.
- `crates/terminal` — `TerminalTransport` (Kitty remote control + `omp` IPC), Agent discovery, git worktree helpers, JSONL transcript tail reading, clarifying-question delivery, fast synchronous `agy` hook handler, and `hypersession install`.
- `crates/voice` — Realtime WebSocket engine (ElevenLabs + OpenAI + Gemini Live), 13 Orchestrator tool schemas & prompts, idle standby/resume with pre-roll, 48kHz/24kHz `rubato` resampling, embedded `aec3`, lock-free mute/PTT gates, and `cpal` audio I/O with graceful `NullAudioIo` fallback.
- `crates/daemon` — `DaemonRuntime`, Unix `ctl` socket server/client, Agent lifecycle reconciliation, event processing, `OrchestratorToolExecutor` (all 13 tools), and `VoiceBridge` wiring Realtime + audio + runtime.
- `crates/cli` — `hypersession` binary: interactive `ratatui` Command-Center TUI, `--headless` daemon mode, `ctl` subcommand, fast `hook agy` subcommand, and `install` subcommand.

## Prerequisites

- **Rust toolchain** (edition 2024, `cargo`)
- **Kitty** terminal with remote control enabled (`allow_remote_control yes`, `listen_on unix:/tmp/kitty`)
- **Audio libraries** (ALSA / PipeWire dev headers for `cpal` on Linux; runs cleanly with `NullAudioIo` fallback when no hardware audio device is present)
- **Voice provider API key** in `.env` (optional for `--headless` / TUI / `ctl` usage): `ELEVENLABS_API_KEY` (default), `OPENAI_API_KEY`, and/or `GEMINI_API_KEY`

## Build & Install

1. Copy `.env.example` to `.env` and fill in your API keys and project roots:
   ```bash
   cp .env.example .env
   ```
2. Build the release binary:
   ```bash
   cargo build --release
   ```
   The binary is written to `target/release/hypersession`.
3. Install hooks and extensions (idempotently merges `~/.gemini/config/hooks.json` without disturbing sibling hooks, installs the `omp` bridge extension into `~/.omp/agent/extensions/hypersession-bridge.ts`, and prints Kitty & compositor hotkey snippets):
   ```bash
   ./target/release/hypersession install
   ```

## Usage

```bash
# Start runtime + Command-Center TUI (gracefully degrades without audio or API keys)
hypersession

# Start runtime without launching the TUI
hypersession --headless

# Override control socket or SQLite DB path
hypersession --headless --socket /tmp/my-hs.sock --db /tmp/my-hs.db

# Control a running instance over the Unix socket
hypersession ctl status
hypersession ctl mute
hypersession ctl unmute
hypersession ctl toggle-mute
hypersession ctl ptt-down
hypersession ctl ptt-up
hypersession ctl ptt-toggle
hypersession ctl toggle-voice
hypersession ctl switch-provider
hypersession ctl switch-provider --provider openai
hypersession ctl switch-provider --provider gemini
hypersession ctl focus-tui

# Fast synchronous hook endpoint (invoked by agy; returns immediately even when daemon is offline)
hypersession hook agy

# Install agy hooks + omp extension and print hotkey snippets
hypersession install
```

## TUI Keybindings

| Key | Action |
| --- | --- |
| `j` / `k` / `↑` / `↓` | Move selection in Agents list |
| `Enter` | Focus selected Agent (updates Focus in SQLite, clears its Attention item, invokes Kitty `focus-window`) |
| `n` | Open Quick Spawn Agent modal (`Tab` switches Project/CLI/Prompt, `Space` on CLI toggles `omp`/`agy`, `Enter` spawns, `Esc` cancels) |
| `a` | Acknowledge selected (or first) Attention Queue item |
| `Space` | Pause / resume everything (mutes mic and disconnects realtime voice; press again to unmute and resume) |
| `v` | Toggle voice active / off |
| `p` | Switch voice provider (`elevenlabs` → `openai` → `gemini`) |
| `q` / `Ctrl+C` | Exit cleanly (removes control socket) |

## Kitty Configuration (`kitty.conf`)

```conf
allow_remote_control yes
listen_on unix:/tmp/kitty
map super+section launch --type=background hypersession ctl focus-tui
map ctrl+shift+m launch --type=background hypersession ctl toggle-mute
map ctrl+shift+p launch --type=background hypersession ctl ptt-toggle
map ctrl+shift+v launch --type=background hypersession ctl toggle-voice
map ctrl+shift+o launch --type=background hypersession ctl switch-provider
```

`hypersession install` automatically writes `~/.config/kitty/hypersession.conf` and adds `include hypersession.conf` to `~/.config/kitty/kitty.conf` (and updates the managed keybind block in `~/.config/hypr/UserConfigs/user_keybinds.lua` when present). You can customize `tui_focus_shortcut` live from TUI Settings (`s` → `Shortcuts` → `tui_focus_shortcut`).

## Wayland / X11 Compositor Keybindings

### Hyprland (`hyprland.conf`)

```conf
bind = SUPER, section, exec, hypersession ctl focus-tui
bind = SUPER, M, exec, hypersession ctl toggle-mute
bind = SUPER, Space, exec, hypersession ctl ptt-down
bindr = SUPER, Space, exec, hypersession ctl ptt-up
bind = SUPER SHIFT, V, exec, hypersession ctl toggle-voice
bind = SUPER SHIFT, P, exec, hypersession ctl switch-provider
```

### Sway / i3

```conf
bindsym $mod+section exec hypersession ctl focus-tui
bindsym $mod+m exec hypersession ctl toggle-mute
bindsym $mod+space exec hypersession ctl ptt-down
bindsym --release $mod+space exec hypersession ctl ptt-up
bindsym $mod+Shift+v exec hypersession ctl toggle-voice
bindsym $mod+Shift+p exec hypersession ctl switch-provider
```

## Environment Variables (`.env`)

| Variable | Default | Purpose |
| --- | --- | --- |
| `DB_PATH` | `./data/hypersession.db` | SQLite WAL state database path |
| `HYPERSESSION_SOCKET` | `$XDG_RUNTIME_DIR/hypersession.sock` (fallback `/tmp/hypersession-$UID.sock`) | Unix control socket override |
| `VOICE_PROVIDER` | `elevenlabs` | Default realtime voice backend (`elevenlabs`, `openai`, or `gemini`) |
| `VOICE_SPEED` | `1.15` | Speaking speed multiplier (`0.25`–`1.5`, OpenAI Realtime only) |
| `VOICE_IDLE_SLEEP_MS` | `15000` | Disconnect Realtime WS into standby after idle ms (`0` disables sleep) |
| `ELEVENLABS_API_KEY` | — | API key for ElevenLabs Realtime Conversations |
| `ELEVENLABS_REALTIME_MODEL` | `eleven_realtime_v1_max` | ElevenLabs Realtime model |
| `ELEVENLABS_REALTIME_VOICE` | `brian` | ElevenLabs Realtime voice (`default`, preset name, or voice ID) |
| `ELEVENLABS_LANGUAGE` | — (optional) | Optional ISO 639-1 language hint (e.g. `en`, `fr`) |
| `ELEVENLABS_TURN_EAGERNESS` | `low` | ElevenLabs Realtime semantic VAD turn eagerness (`low`, `medium`, or `high`) |
| `ELEVENLABS_API_BASE_URL` | `https://api.elevenlabs.io` | ElevenLabs API base URL (Global, US, EU, India, or Singapore regional endpoint) |
| `OPENAI_API_KEY` | — | API key for OpenAI Realtime (and fallback key for Turn Summarizer) |
| `OPENAI_REALTIME_MODEL` | `gpt-realtime` | OpenAI Realtime model |
| `OPENAI_REALTIME_VOICE` | `marin` | OpenAI Realtime voice |
| `GEMINI_API_KEY` | — | API key for Gemini Live API (`GOOGLE_API_KEY` also accepted) |
| `GEMINI_LIVE_MODEL` | `gemini-live-1` | Gemini Live model |
| `GEMINI_LIVE_VOICE` | `Kore` | Gemini Live preset voice |
| `GEMINI_LANGUAGE` | — (optional) | Optional BCP-47 language/locale hint (e.g. `fr-FR`, `en-US`) |
| `GEMINI_THINKING_LEVEL` | — (optional) | Optional thinking level (`minimal`, `low`, `medium`, `high`) |
| `GEMINI_VAD_SILENCE_DURATION_MS` | `1000` | Gemini Live VAD end-of-speech silence duration in ms (`100`–`10000`) |
| `GEMINI_CUSTOM_VOCABULARY` | — (optional) | Optional comma-separated `customVocabulary` terms for Gemini Live `inputAudioTranscription` |
| `GEMINI_API_BASE_URL` | `https://generativelanguage.googleapis.com` | Gemini API base URL override |
| `SUMMARIZER_API_URL` | `https://api.openai.com/v1/chat/completions` | OpenAI-compatible chat/completions endpoint for Turn Summarizer |
| `SUMMARIZER_API_KEY` | falls back to `OPENAI_API_KEY` | Turn Summarizer bearer key (deterministic fallback when unset) |
| `SUMMARIZER_MODEL` | `gpt-4.1-mini` | Turn Summarizer model (legacy alias `OPENAI_SUMMARIZER_MODEL` supported) |
| `PROJECT_ROOTS` | `~/Codes` | Comma-separated roots scanned for git repositories |
| `TUI_FOCUS_SHORTCUT` | `super+section` | Shortcut chord for `hypersession ctl focus-tui` (`SUPER + §`), customizable live in TUI Settings |

## Verification

```bash
cargo test --workspace
cargo build --release
```
