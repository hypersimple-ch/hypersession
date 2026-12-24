# Hypersession

Voice-first coordination layer that lets a user steer multiple concurrent coding agents through a single spoken conversation.

## Language

**Hypersession**:
A voice-led working session that coordinates multiple concurrent Workers from a single conversation.
_Avoid_: voice layer, main session

**Orchestrator**:
The conversational agent the user speaks with to discuss progress, dispatch requests to Workers, and receive updates without editing code directly.
_Avoid_: voice agent, agent de discussion, router

**Worker**:
An external coding agent — either adopted from an already-running session or spawned for a new task — that works autonomously and escalates only when finished, blocked on clarification, or failed.
_Avoid_: subagent, agent, session, tab

**Focus**:
The Worker currently targeted by the Orchestrator as the active subject of conversation; shifting Focus brings that Worker into view, while browsing other Workers directly does not shift Focus.
_Avoid_: active chat, selected window, active tab

## Coordination

**Dispatch**:
An autonomous request or follow-up sent by the Orchestrator to a Worker whenever the Orchestrator lacks context to answer or the user issues a directive.
_Avoid_: forward, prompt relay

**Attention Queue**:
The ordered list of pending Worker updates (completed, needs input, or failed) held until the current spoken exchange ends.
_Avoid_: notification queue, inbox, event buffer

**Turn Boundary**:
The end of the current spoken exchange on the focused Worker, where the Orchestrator drains the Attention Queue and may shift Focus.
_Avoid_: pause, idle window

**Briefing**:
A concise spoken summary of every Worker waiting in the Attention Queue and what each needs to move forward, delivered when multiple Workers wait so the user picks the next Focus.
_Avoid_: digest, status dump
