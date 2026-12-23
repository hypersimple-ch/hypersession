import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import type { VoiceProvider } from "@hypersession/shared";

const WORKSPACE_ROOT = path.resolve(import.meta.dir, "../../..");

export function loadWorkspaceEnv(targetEnv: NodeJS.ProcessEnv = process.env): void {
  const candidates = [
    path.join(WORKSPACE_ROOT, ".env"),
    path.resolve(process.cwd(), ".env"),
  ];
  const seen = new Set<string>();
  for (const filePath of candidates) {
    if (seen.has(filePath) || !fs.existsSync(filePath)) continue;
    seen.add(filePath);
    const content = fs.readFileSync(filePath, "utf8");
    for (const rawLine of content.split(/\r?\n/)) {
      const line = rawLine.trim();
      if (!line || line.startsWith("#")) continue;
      const eq = line.indexOf("=");
      if (eq <= 0) continue;
      const key = line.slice(0, eq).trim();
      if (!key || targetEnv[key] !== undefined) continue;
      let value = line.slice(eq + 1).trim();
      if (
        (value.startsWith('"') && value.endsWith('"')) ||
        (value.startsWith("'") && value.endsWith("'"))
      ) {
        value = value.slice(1, -1);
      }
      targetEnv[key] = value;
    }
  }
}

export interface ServerConfig {
  port: number;
  host: string;
  dbPath: string;
  voiceProvider: VoiceProvider;
  voiceSpeed: number;
  voiceIdleSleepMs: number;
  elevenLabsApiKey: string | null;
  elevenLabsRealtimeModel: string;
  elevenLabsRealtimeVoice: string;
  elevenLabsLanguage: string | null;
  elevenLabsApiBaseUrl: string;
  openAiApiKey: string | null;
  openAiRealtimeModel: string;
  openAiRealtimeVoice: string;
  summarizerApiUrl: string;
  summarizerApiKey: string | null;
  summarizerModel: string;
  paseoUrl: string;
  paseoPassword: string | null;
  paseoDefaultProvider: string;
  projectRoots: string[];
  autoApproveTools: boolean;
}

function expandHome(input: string): string {
  if (input === "~") return os.homedir();
  if (input.startsWith("~/")) return path.join(os.homedir(), input.slice(2));
  return input;
}

function parseList(raw: string | undefined, fallback: string[]): string[] {
  if (!raw || !raw.trim()) return fallback;
  return raw
    .split(",")
    .map((entry) => entry.trim())
    .filter(Boolean)
    .map(expandHome);
}

function parseVoiceSpeed(raw: string | undefined, fallback = 1.15): number {
  if (!raw || !raw.trim()) return fallback;
  const parsed = Number(raw);
  if (!Number.isFinite(parsed)) return fallback;
  return Math.min(1.5, Math.max(0.25, parsed));
}

function resolveDefaultVoiceProvider(
  explicit: string | undefined,
  elevenLabsApiKey: string | null,
  openAiApiKey: string | null,
): VoiceProvider {
  const normalized = explicit?.trim().toLowerCase();
  if (normalized === "elevenlabs" || normalized === "openai") {
    return normalized;
  }
  if (elevenLabsApiKey) return "elevenlabs";
  if (openAiApiKey) return "openai";
  return "elevenlabs";
}

export function loadConfig(env: NodeJS.ProcessEnv = process.env): ServerConfig {
  const port = Number(env.PORT ?? "4310");
  const rawIdleSleepMs =
    env.VOICE_IDLE_SLEEP_MS !== undefined && env.VOICE_IDLE_SLEEP_MS.trim() !== ""
      ? Number(env.VOICE_IDLE_SLEEP_MS)
      : 30000;
  const voiceIdleSleepMs =
    Number.isFinite(rawIdleSleepMs) && rawIdleSleepMs >= 0 ? Math.floor(rawIdleSleepMs) : 30000;
  const elevenLabsApiKey = env.ELEVENLABS_API_KEY?.trim() || null;
  const openAiApiKey = env.OPENAI_API_KEY?.trim() || null;

  return {
    port: Number.isFinite(port) && port > 0 ? port : 4310,
    host: env.HOST?.trim() || "127.0.0.1",
    dbPath: path.resolve(
      WORKSPACE_ROOT,
      expandHome(env.DB_PATH?.trim() || "./data/hypersession.db"),
    ),
    voiceProvider: resolveDefaultVoiceProvider(
      env.VOICE_PROVIDER,
      elevenLabsApiKey,
      openAiApiKey,
    ),
    voiceSpeed: parseVoiceSpeed(env.VOICE_SPEED),
    voiceIdleSleepMs,
    elevenLabsApiKey,
    elevenLabsRealtimeModel: env.ELEVENLABS_REALTIME_MODEL?.trim() || "eleven_realtime_v1_max",
    elevenLabsRealtimeVoice: env.ELEVENLABS_REALTIME_VOICE?.trim() || "brian",
    elevenLabsLanguage: env.ELEVENLABS_LANGUAGE?.trim() || null,
    elevenLabsApiBaseUrl: (
      env.ELEVENLABS_API_BASE_URL?.trim() || "https://api.elevenlabs.io"
    ).replace(/\/+$/, ""),
    openAiApiKey,
    openAiRealtimeModel: env.OPENAI_REALTIME_MODEL?.trim() || "gpt-realtime",
    openAiRealtimeVoice: env.OPENAI_REALTIME_VOICE?.trim() || "marin",
    summarizerApiUrl:
      env.SUMMARIZER_API_URL?.trim() || "https://api.openai.com/v1/chat/completions",
    summarizerApiKey: env.SUMMARIZER_API_KEY?.trim() || openAiApiKey,
    summarizerModel:
      env.SUMMARIZER_MODEL?.trim() || env.OPENAI_SUMMARIZER_MODEL?.trim() || "gpt-4.1-mini",
    paseoUrl: (env.PASEO_URL?.trim() || "http://127.0.0.1:6767").replace(/\/+$/, ""),
    paseoPassword: env.PASEO_PASSWORD?.trim() || null,
    paseoDefaultProvider: env.PASEO_DEFAULT_PROVIDER?.trim() || "omp",
    projectRoots: parseList(env.PROJECT_ROOTS, [path.join(os.homedir(), "Codes")]),
    autoApproveTools: (env.AUTO_APPROVE_TOOLS ?? "true").toLowerCase() !== "false",
  };
}
