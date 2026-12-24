---
status: superseded by ADR-0005
---

# Drive Workers via Paseo (Native `omp` / ACP Providers)

Workers are external coding agents managed by the Paseo daemon rather than reimplementing an agent loop or scraping raw PTY output. We start with `omp` via Paseo's native `omp` provider (or plugin ACP provider) so structured clarifying prompts (`ask` / ACP `elicitation/create`) surface uniformly as `kind: "question"` requests, while keeping ACP compatibility for other coding agents later.

## Considered Options

- **Paseo native `omp` / plugin ACP provider**: Preserves structured questions (`kind: "question"`), mid-flight `steer`/`queue`/`interrupt`, session persistence, and multi-agent ACP extensibility.
- **Paseo built-in ACP provider only**: Uniform across ACP agents, but does not advertise `elicitation/create`, forcing clarifications into plain end-of-turn text.
- **Direct ACP client in Hypersession**: Full control over `omp acp`, but duplicates Worker lifecycle, worktree, and timeline plumbing.

## Consequences

- Routine tool/file permissions are auto-approved (`toolPolicy.preapproved` + dynamic `respondToPermission`) so Workers run autonomously; only clarifying questions (`kind: "question"`) or explicit user-requested confirmations escalate to voice.
- Mid-flight instructions use Paseo `activeTurnBehavior` (`steer` / `queue`); explicit cancellation uses `DaemonClient.cancelAgent` (or raw `/ws` `cancel_agent_request`).
