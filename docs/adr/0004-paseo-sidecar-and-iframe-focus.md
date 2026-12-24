---
status: superseded by ADR-0005
---

# Paseo Sidecar Integration with Embedded Iframe Focus

Hypersession runs as a sidecar client on top of the Paseo daemon (`@getpaseo/client` + `/ws`) and embeds Paseo's self-hosted Web UI in an `<iframe>` inside the Hypersession web shell (which adds the voice HUD and Attention Queue). Because Paseo exposes direct agent URLs (`/h/<serverId>/agent/<agentId>`) and sets no `X-Frame-Options` or `frame-ancestors` CSP headers, switching Focus updates the iframe `src` without forking Paseo.

## Considered Options

- **Paseo sidecar + embedded `<iframe>`**: Delegates Worker lifecycle, git worktrees, timelines, and chat/diff UI to Paseo with zero fork maintenance; Hypersession focuses solely on the voice Orchestrator layer.
- **Paseo daemon + custom UI (shadcn AI Elements + `@pierre/diffs`)**: Instant Focus switching without iframe reloads and custom preview panes, but requires building and maintaining a full agent chat/diff UI.
- **Fork Paseo**: Native in-app Focus and voice HUD integration, but incurs ongoing rebase cost on a fast-moving repo.

## Consequences

- Paseo's `/ws` protocol has no remote-focus RPC, so automatic Focus switching relies on navigating the embedded `<iframe>` URL (incurring a brief reload per switch).
- Cancellation and git diffs are not on the public `PaseoClient` handle; the sidecar uses `@getpaseo/client/internal/daemon-client` (`cancelAgent`, `observeDiff`/`getCheckoutDiff`) or raw `/ws` messages.
- Paseo's built-in browser preview (`browser_*` MCP) is desktop-only and not controllable inside the web iframe.
- Embedding is not a documented Paseo contract; if a reverse proxy or future Paseo release adds frame-blocking headers, Hypersession will proxy the Paseo Web UI locally on the same origin.
- Live timeline subscriptions are not replayed across reconnects; the sidecar tracks cursors and calls `timeline.refetch()` on reconnect to avoid missing `user_message` or turn events.
