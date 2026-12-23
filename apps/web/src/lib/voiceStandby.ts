import type { VoiceConversationRole, VoiceConversationTurn } from "@hypersession/shared";

export interface LocalSpeechDetectorOptions {
  minRmsThreshold?: number;
  noiseFloorMultiplier?: number;
  initialNoiseFloor?: number;
  minNoiseFloor?: number;
  maxNoiseFloor?: number;
  noiseAlpha?: number;
  minSpeechFrames?: number;
}

export interface SpeechDetectionResult {
  rms: number;
  threshold: number;
  isSpeechFrame: boolean;
  speechConfirmed: boolean;
}

export function computeRms(samples: Float32Array): number {
  const len = samples.length;
  if (len === 0) return 0;
  let sumSq = 0;
  for (let i = 0; i < len; i++) {
    const sample = samples[i]!;
    sumSq += sample * sample;
  }
  return Math.sqrt(sumSq / len);
}

/**
 * Lightweight local energy VAD with an adaptive ambient noise floor and
 * consecutive-frame confirmation to avoid waking on clicks or steady room noise.
 */
export class LocalSpeechDetector {
  private readonly minRmsThreshold: number;
  private readonly noiseFloorMultiplier: number;
  private readonly minNoiseFloor: number;
  private readonly maxNoiseFloor: number;
  private readonly noiseAlpha: number;
  private readonly minSpeechFrames: number;
  private readonly initialNoiseFloor: number;

  private noiseFloor: number;
  private consecutiveSpeechFrames = 0;

  constructor(options: LocalSpeechDetectorOptions = {}) {
    this.minRmsThreshold = options.minRmsThreshold ?? 0.018;
    this.noiseFloorMultiplier = options.noiseFloorMultiplier ?? 3.0;
    this.minNoiseFloor = options.minNoiseFloor ?? 0.001;
    this.maxNoiseFloor = options.maxNoiseFloor ?? 0.05;
    this.noiseAlpha = options.noiseAlpha ?? 0.05;
    this.minSpeechFrames = Math.max(1, options.minSpeechFrames ?? 2);
    this.initialNoiseFloor = options.initialNoiseFloor ?? 0.004;
    this.noiseFloor = this.initialNoiseFloor;
  }

  get currentNoiseFloor(): number {
    return this.noiseFloor;
  }

  reset(resetNoiseFloor = false): void {
    this.consecutiveSpeechFrames = 0;
    if (resetNoiseFloor) {
      this.noiseFloor = this.initialNoiseFloor;
    }
  }

  processFrame(samples: Float32Array): SpeechDetectionResult {
    const rms = computeRms(samples);
    const threshold = Math.max(
      this.minRmsThreshold,
      this.noiseFloor * this.noiseFloorMultiplier,
    );
    const isSpeechFrame = rms >= threshold;

    if (isSpeechFrame) {
      this.consecutiveSpeechFrames += 1;
    } else {
      this.consecutiveSpeechFrames = 0;
      // Ignore digital-zero muted frames so the ambient noise floor stays calibrated.
      if (rms > 0) {
        const nextFloor =
          this.noiseFloor * (1 - this.noiseAlpha) + rms * this.noiseAlpha;
        this.noiseFloor = Math.min(
          this.maxNoiseFloor,
          Math.max(this.minNoiseFloor, nextFloor),
        );
      }
    }

    return {
      rms,
      threshold,
      isSpeechFrame,
      speechConfirmed: this.consecutiveSpeechFrames >= this.minSpeechFrames,
    };
  }
}

/**
 * Fixed-capacity circular buffer storing recent raw mic audio frames while sleeping
 * so the user's opening syllables are preserved when auto-waking.
 */
export class AudioFrameRingBuffer {
  private readonly slots: Array<Float32Array | undefined>;
  private readonly capacity: number;
  private writeIndex = 0;
  private count = 0;

  constructor(capacity = 12) {
    this.capacity = Math.max(1, capacity);
    this.slots = new Array<Float32Array | undefined>(this.capacity);
  }

  get size(): number {
    return this.count;
  }

  push(frame: Float32Array): void {
    this.slots[this.writeIndex] = frame;
    this.writeIndex = (this.writeIndex + 1) % this.capacity;
    if (this.count < this.capacity) {
      this.count += 1;
    }
  }

  drain(): Float32Array[] {
    if (this.count === 0) return [];
    const out = new Array<Float32Array>(this.count);
    const start =
      this.count < this.capacity ? 0 : this.writeIndex;
    for (let i = 0; i < this.count; i++) {
      const idx = (start + i) % this.capacity;
      out[i] = this.slots[idx]!;
      this.slots[idx] = undefined;
    }
    this.writeIndex = 0;
    this.count = 0;
    return out;
  }

  clear(): void {
    if (this.count === 0) return;
    this.slots.fill(undefined);
    this.writeIndex = 0;
    this.count = 0;
  }
}

/**
 * Bounded FIFO queue holding pre-roll + speech frames captured during the wake handshake.
 */
export class WakeAudioBuffer {
  private readonly maxFrames: number;
  private frames: Float32Array[] = [];

  constructor(maxFrames = 200) {
    this.maxFrames = Math.max(1, maxFrames);
  }

  get size(): number {
    return this.frames.length;
  }

  seed(initialFrames: Float32Array[]): void {
    if (initialFrames.length >= this.maxFrames) {
      this.frames = initialFrames.slice(-this.maxFrames);
      return;
    }
    this.frames = initialFrames.slice();
  }

  push(frame: Float32Array): void {
    if (this.frames.length >= this.maxFrames) {
      this.frames.shift();
    }
    this.frames.push(frame);
  }

  drain(): Float32Array[] {
    if (this.frames.length === 0) return [];
    const out = this.frames;
    this.frames = [];
    return out;
  }

  clear(): void {
    this.frames = [];
  }
}

function compactText(text: string, maxChars: number): string {
  const normalized = text.replace(/\s+/g, " ").trim();
  if (normalized.length <= maxChars) return normalized;
  return `${normalized.slice(0, Math.max(1, maxChars - 1))}…`;
}

/**
 * Bounded client-side log of spoken turns, tool actions, and silent context syncs
 * sent back to `/api/voice/session` when waking from standby.
 */
export class ConversationHistoryBuffer {
  private readonly maxEntries: number;
  private readonly maxEntryChars: number;
  private entries: VoiceConversationTurn[] = [];

  constructor(maxEntries = 30, maxEntryChars = 500) {
    this.maxEntries = Math.max(1, maxEntries);
    this.maxEntryChars = Math.max(32, maxEntryChars);
  }

  get size(): number {
    return this.entries.length;
  }

  push(role: VoiceConversationRole, text: string, timestamp?: string): void {
    const cleaned = compactText(text, this.maxEntryChars);
    if (!cleaned) return;
    if (this.entries.length >= this.maxEntries) {
      this.entries.shift();
    }
    this.entries.push({
      role,
      text: cleaned,
      timestamp: timestamp ?? new Date().toISOString(),
    });
  }

  recordToolCall(name: string, argumentsJson: string, output: unknown): void {
    const compactArgs = compactText(argumentsJson || "{}", 140);
    let outputStr: string;
    try {
      outputStr = typeof output === "string" ? output : JSON.stringify(output);
    } catch {
      outputStr = String(output);
    }
    const compactOut = compactText(outputStr ?? "", 220);
    this.push("tool", `${name}(${compactArgs}) => ${compactOut}`);
  }

  snapshot(): VoiceConversationTurn[] {
    return this.entries.slice();
  }

  clear(): void {
    this.entries = [];
  }
}

/**
 * Tracks all active voice/tool/playback signals to determine when the Realtime
 * connection is genuinely silent and eligible to enter standby.
 */
export class IdleActivityTracker {
  private userSpeaking = false;
  private assistantResponding = false;
  private outputAudioPlaying = false;
  private inFlightToolCalls = 0;
  private playbackEndsAtMs = 0;

  setUserSpeaking(active: boolean): void {
    this.userSpeaking = active;
  }

  setAssistantResponding(active: boolean): void {
    this.assistantResponding = active;
  }

  setOutputAudioPlaying(active: boolean): void {
    this.outputAudioPlaying = active;
  }

  setPlaybackEndsAtMs(endsAtMs: number): void {
    this.playbackEndsAtMs = Math.max(this.playbackEndsAtMs, endsAtMs);
  }

  clearPlaybackEndsAt(): void {
    this.playbackEndsAtMs = 0;
  }

  beginToolCall(): void {
    this.inFlightToolCalls += 1;
  }

  endToolCall(): void {
    this.inFlightToolCalls = Math.max(0, this.inFlightToolCalls - 1);
  }

  reset(): void {
    this.userSpeaking = false;
    this.assistantResponding = false;
    this.outputAudioPlaying = false;
    this.inFlightToolCalls = 0;
    this.playbackEndsAtMs = 0;
  }

  isBusy(nowMs: number): boolean {
    return (
      this.userSpeaking ||
      this.assistantResponding ||
      this.outputAudioPlaying ||
      this.inFlightToolCalls > 0 ||
      this.playbackEndsAtMs > nowMs
    );
  }

  /**
   * Returns ms to wait before entering sleep, or null if auto-sleep is disabled
   * or an active speech/response/tool operation is still in progress.
   */
  nextSleepDelayMs(nowMs: number, idleSleepMs: number): number | null {
    if (!Number.isFinite(idleSleepMs) || idleSleepMs <= 0) return null;
    if (
      this.userSpeaking ||
      this.assistantResponding ||
      this.outputAudioPlaying ||
      this.inFlightToolCalls > 0
    ) {
      return null;
    }
    const remainingPlaybackMs = Math.max(0, this.playbackEndsAtMs - nowMs);
    return remainingPlaybackMs + idleSleepMs;
  }
}
