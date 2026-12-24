---
status: accepted
---

# Rust Single-Process Voice Engine, Embedded AEC, and Command-Center TUI

Hypersession is rewritten as a single-process Rust binary that runs the native realtime voice engine, SQLite state store, backend LLM Summarizer, Worker watcher, and a Command-Center TUI in the launching Kitty window (with an optional `--headless` flag), exposing a local Unix socket (`$XDG_RUNTIME_DIR/hypersession.sock`) for external controls. Both ElevenLabs Realtime and OpenAI Realtime use the same WebSocket PCM16 24kHz transport with embedded acoustic echo cancellation (AEC) so hands-free voice works on speakers without a browser or WebRTC stack.

## Considered Options

- **Rust single-process + WS PCM16 24kHz + embedded AEC + `ctl` socket (chosen)**: One transport protocol for both Realtime providers, speaker-safe AEC everywhere, clean lifecycle (`q`/`Ctrl+C` stops voice with no orphan daemon), and sub-millisecond external PTT/Mute/Toggle via `hypersession ctl`.
- **Browser WebRTC / thin web HUD**: Keeps browser AEC, but still requires a running browser tab.
- **WebRTC for OpenAI + WebSocket for ElevenLabs**: Doubles transport/audio complexity in Rust (`webrtc-rs`/ICE/SDP) since ElevenLabs Realtime is WebSocket-only.
- **Detached background daemon**: Survives closing the TUI tab, but adds lifecycle management and orphan-process risk compared to a single foreground Command-Center process.
- **Global `evdev` keyboard grab**: Works outside Kitty without compositor bindings, but requires `/dev/input` (`input` group) permissions.

## Consequences

- Embedding AEC (e.g. `webrtc-audio-processing`) introduces a native C++ build dependency in the Rust workspace.
- PTT, Mute, and Voice Toggle work directly inside the TUI tab and from any other Kitty tab or application via Kitty (`kitty.conf`) or Wayland/X11 compositor bindings calling `hypersession ctl <action>`.
- Replaces ADR-0002.
