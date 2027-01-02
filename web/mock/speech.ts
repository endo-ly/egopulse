// Mock of the speech APIs (crates/egopulse-channels/src/web/speech.rs) and of the speech
// parts of GET / PATCH /api/config.

interface Secret {
  kind: string | null;
  ref: string | null;
  origin: string | null;
  configured: boolean;
}

interface ProviderDefinition {
  kind: "command" | "worker" | "openai_speech";
  command?: string[];
  timeout_secs?: number;
  idle_timeout_secs?: number;
  base_url?: string;
  model?: string;
  response_format?: string;
  options?: Record<string, unknown>;
  api_key?: { action: "replace" | "remove" };
}

type Provider = Omit<ProviderDefinition, "api_key"> & { api_key?: Secret };

interface Voice {
  file?: string;
  preset?: string;
  provider?: string;
}

interface Tts {
  default_provider: string | null;
  max_concurrency: number;
  max_chunk_chars: number;
  cache_max_bytes: number;
  providers: Record<string, Provider>;
}

const DEFAULTS = { max_concurrency: 1, max_chunk_chars: 220, cache_max_bytes: 536_870_912 };
const PROVIDER_DEFAULTS = { timeout_secs: 60, idle_timeout_secs: 300, response_format: "wav" };
const LIMITS = {
  max_concurrency: { min: 1, max: 32 },
  max_chunk_chars: { min: 20, max: 4096 },
  cache_max_bytes: { min: 1_048_576 },
};
const AUDIO_FORMATS = ["wav", "mp3", "ogg", "oga", "opus", "m4a", "aac", "flac", "webm"];
const NO_SECRET: Secret = { kind: null, ref: null, origin: null, configured: false };

let tts: Tts | null = {
  ...DEFAULTS,
  default_provider: "irodori",
  providers: {
    irodori: {
      kind: "worker",
      command: ["irodori-cpu", "worker", "--model", "/models/irodori.gguf"],
      timeout_secs: 60,
      idle_timeout_secs: 300,
      options: {},
    },
    openai_compat: {
      kind: "openai_speech",
      base_url: "http://127.0.0.1:8080/v1",
      model: "tts-1",
      response_format: "wav",
      timeout_secs: 60,
      options: {},
      api_key: { kind: "env", ref: "TTS_API_KEY", origin: "dotenv", configured: true },
    },
  },
};

const VOICES = new Map<string, Voice>([
  ["lyre", { file: "lyre.voice.gguf" }],
  ["ace", { preset: "alloy", provider: "openai_compat" }],
  ["vega", { file: "missing.voice.gguf" }],
]);
const VOICE_FILES: Record<string, string[]> = { lyre: ["lyre.voice.gguf"], ace: ["ace.voice.gguf"] };

export function voiceEnabled(agentId: string): boolean {
  const voice = VOICES.get(agentId);
  return voice !== undefined && tts !== null && Boolean(voice.provider ?? tts.default_provider);
}

export function speechConfigPayload() {
  const current = tts ?? { ...DEFAULTS, default_provider: null, providers: {} };
  return {
    tts: {
      enabled: tts !== null,
      ...current,
      providers: Object.entries(current.providers)
        .sort(([a], [b]) => a.localeCompare(b))
        .map(([id, provider]) => ({ id, ...provider, used_by: usersOf(id) })),
      defaults: PROVIDER_DEFAULTS,
      audio_formats: AUDIO_FORMATS,
      limits: LIMITS,
    },
  };
}

export function agentVoicePayload(agentId: string) {
  const voice = VOICES.get(agentId);
  const files = VOICE_FILES[agentId] ?? [];
  return {
    voice: voice
      ? {
          file: voice.file ?? null,
          preset: voice.preset ?? null,
          provider: voice.provider ?? null,
          effective_provider: voice.provider ?? tts?.default_provider ?? null,
          file_exists: voice.file ? files.includes(voice.file) : null,
        }
      : null,
    available_voice_files: files,
  };
}

function usersOf(providerId: string): string[] {
  return [...VOICES].filter(([, voice]) => voice.provider === providerId).map(([agentId]) => agentId);
}

/** Applies `voice` of an agent PATCH; returns an error code when rejected. */
export function patchAgentVoice(agentId: string, voice: Voice | null): string | null {
  if (voice === null) {
    VOICES.delete(agentId);
    return null;
  }
  if (Boolean(voice.file) === Boolean(voice.preset)) return "invalid_config";
  if (voice.provider && !tts?.providers[voice.provider]) return "invalid_config";
  VOICES.set(agentId, voice);
  return null;
}

/** Applies PATCH /api/config/speech/tts; returns an error code when rejected. */
export function patchSpeech(changes: Record<string, unknown>): string | null {
  const { enabled, providers = {}, ...settings } = changes as {
    enabled?: boolean;
    providers?: Record<string, ProviderDefinition | null>;
  } & Partial<Tts>;
  if (enabled === false) {
    if (Object.keys(tts?.providers ?? {}).some((id) => usersOf(id).length > 0)) return "provider_in_use";
    tts = null;
    return null;
  }
  if (!tts && !enabled) return "speech_tts_disabled";
  const next: Tts = structuredClone(tts ?? { ...DEFAULTS, default_provider: null, providers: {} });
  Object.assign(next, settings);
  for (const [id, definition] of Object.entries(providers)) {
    if (definition === null) {
      if (usersOf(id).length > 0) return "provider_in_use";
      delete next.providers[id];
      continue;
    }
    const { api_key, ...rest } = definition;
    let secret = next.providers[id]?.api_key ?? NO_SECRET;
    if (api_key?.action === "remove") secret = NO_SECRET;
    if (api_key?.action === "replace") {
      secret = { kind: "env", ref: `TTS_${id.toUpperCase()}_API_KEY`, origin: "dotenv", configured: true };
    }
    next.providers[id] = {
      options: {},
      timeout_secs: PROVIDER_DEFAULTS.timeout_secs,
      ...rest,
      ...(rest.kind === "openai_speech" ? { api_key: secret } : {}),
    };
  }
  if (next.default_provider && !next.providers[next.default_provider]) return "invalid_config";
  tts = next;
  return null;
}

export function speechPlan(chatId: number, messageId: string, agentId: string, content: string) {
  const count = Math.min(4, Math.max(1, Math.ceil(content.length / 120)));
  const planId = `sp_${chatId}_${messageId}`;
  return {
    ok: true,
    plan_id: planId,
    agent_id: agentId,
    chunks: Array.from({ length: count }, (_, index) => ({
      index,
      asset_key: `${planId}_${index}`,
      ready: false,
      url: `/api/speech/plans/${encodeURIComponent(planId)}/chunks/${index}`,
    })),
  };
}

/** A short 16-bit mono tone, pitched by chunk so the order is audible. */
export function speechChunkWav(index: number): Buffer {
  const rate = 16_000;
  const samples = Math.round(rate * 0.9);
  const data = Buffer.alloc(samples * 2);
  const frequency = 330 * (1 + index / 4);
  for (let i = 0; i < samples; i += 1) {
    const envelope = Math.min(1, i / 400, (samples - i) / 400);
    data.writeInt16LE(Math.round(Math.sin((2 * Math.PI * frequency * i) / rate) * envelope * 6000), i * 2);
  }
  const header = Buffer.alloc(44);
  header.write("RIFF", 0);
  header.writeUInt32LE(36 + data.length, 4);
  header.write("WAVEfmt ", 8);
  header.writeUInt32LE(16, 16);
  header.writeUInt16LE(1, 20);
  header.writeUInt16LE(1, 22);
  header.writeUInt32LE(rate, 24);
  header.writeUInt32LE(rate * 2, 28);
  header.writeUInt16LE(2, 32);
  header.writeUInt16LE(16, 34);
  header.write("data", 36);
  header.writeUInt32LE(data.length, 40);
  return Buffer.concat([header, data]);
}
