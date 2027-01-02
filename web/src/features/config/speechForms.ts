import type {
  AgentConfigEntry,
  RuntimeConfig,
  SpeechProviderEntry,
  SpeechProviderKind,
  SpeechTtsConfig,
} from "../../shared/api/config";
import type { EditTarget } from "./configForms";
import type { FieldSpec, FormValues, SecretChange } from "./EditForm";

const MIB = 1024 * 1024;

export const PROVIDER_KIND_LABELS: Record<SpeechProviderKind, string> = {
  command: "Command, run once per chunk",
  worker: "Worker, a resident process",
  openai_speech: "OpenAI-compatible API",
};

export const NEW_SPEECH_PROVIDER_CARD = "speech-provider-new";

export function speechProviderCard(id: string): string {
  return `speech-provider:${id}`;
}

/** The global speech settings. Turning speech off removes the whole block. */
export function speechTarget(config: RuntimeConfig): EditTarget {
  const tts = config.speech.tts;
  const { limits } = tts;
  const users = tts.providers.filter((provider) => provider.used_by.length > 0);
  const enabled = (draft: FormValues) => draft.enabled === true;
  const count = tts.providers.length;
  const minCacheMib = Math.ceil(limits.cache_max_bytes.min / MIB);
  return {
    target: { kind: "speech" },
    values: {
      enabled: tts.enabled,
      default_provider: tts.default_provider,
      max_concurrency: tts.max_concurrency,
      max_chunk_chars: tts.max_chunk_chars,
      cache_max_mib: tts.cache_max_bytes / MIB,
    },
    specs: [
      {
        key: "enabled",
        label: "Text to speech",
        kind: "toggle",
        readOnlyReason:
          users.length > 0
            ? `Cannot be turned off while agents name a provider: ${users
                .map((provider) => `${provider.used_by.join(", ")} uses ${provider.id}`)
                .join("; ")}.`
            : undefined,
        warning: (draft) =>
          tts.enabled && !enabled(draft)
            ? `Saving removes the speech settings${
                count > 0 ? ` and ${count === 1 ? "the provider definition" : `all ${count} provider definitions`}` : ""
              }.`
            : null,
      },
      {
        key: "default_provider",
        label: "Default provider",
        kind: "select",
        nullable: true,
        visible: enabled,
        options: () => tts.providers.map((provider) => ({ value: provider.id, label: provider.id })),
        hint: "Used by voices that do not name a provider.",
      },
      {
        key: "max_concurrency",
        label: "Parallel syntheses",
        kind: "number",
        min: limits.max_concurrency.min,
        max: limits.max_concurrency.max,
        visible: enabled,
      },
      {
        key: "max_chunk_chars",
        label: "Chunk length",
        kind: "number",
        min: limits.max_chunk_chars.min,
        max: limits.max_chunk_chars.max,
        visible: enabled,
        hint: "Characters synthesized at a time.",
      },
      { key: "cache_max_mib", label: "Audio cache (MiB)", kind: "number", min: minCacheMib, visible: enabled },
    ],
    toPatch: speechSettingsPatch,
  };
}

function speechSettingsPatch(changes: FormValues): Record<string, unknown> {
  if (changes.enabled === false) return { enabled: false };
  const { cache_max_mib, ...rest } = changes;
  if (cache_max_mib === undefined) return rest;
  return { ...rest, cache_max_bytes: (cache_max_mib as number) * MIB };
}

/** Whether one line per argument reproduces the command exactly. */
function fitsLines(command: string[]): boolean {
  return command.every((argument) => argument.trim() !== "" && !argument.includes("\n"));
}

/** Non-blank lines, each one argument exactly as written. */
function commandArguments(text: string): string[] {
  return text.split("\n").filter((line) => line.trim() !== "");
}

function parseOptions(text: string): Record<string, unknown> | null {
  if (text.trim() === "") return {};
  try {
    const parsed: unknown = JSON.parse(text);
    return typeof parsed === "object" && parsed !== null && !Array.isArray(parsed)
      ? (parsed as Record<string, unknown>)
      : null;
  } catch {
    return null;
  }
}

/**
 * A complete provider definition: the server replaces the old one with it.
 * `storedCommand` is an unedited command, sent back exactly as it was stored.
 */
function providerDefinition(values: FormValues, storedCommand?: string[]): Record<string, unknown> {
  const kind = values.kind as SpeechProviderKind;
  const common = {
    kind,
    timeout_secs: values.timeout_secs,
    options: parseOptions(values.options as string),
  };
  if (kind !== "openai_speech") {
    return {
      ...common,
      command: storedCommand ?? commandArguments(values.command as string),
      ...(kind === "worker" ? { idle_timeout_secs: values.idle_timeout_secs } : {}),
    };
  }
  const apiKey = values.api_key as SecretChange;
  return {
    ...common,
    base_url: (values.base_url as string).trim(),
    model: (values.model as string).trim(),
    response_format: values.response_format,
    ...(apiKey.action === "keep" ? {} : { api_key: apiKey }),
  };
}

function providerValues({ defaults }: SpeechTtsConfig, provider: SpeechProviderEntry | null): FormValues {
  return {
    kind: provider?.kind ?? "command",
    command: provider?.command?.join("\n") ?? "",
    base_url: provider?.base_url ?? "",
    model: provider?.model ?? "",
    response_format: provider?.response_format ?? defaults.response_format,
    api_key: { action: "keep" },
    timeout_secs: provider?.timeout_secs ?? defaults.timeout_secs,
    idle_timeout_secs: provider?.idle_timeout_secs ?? defaults.idle_timeout_secs,
    options:
      provider && Object.keys(provider.options).length > 0 ? JSON.stringify(provider.options, null, 2) : "",
  };
}

function providerSpecs(tts: SpeechTtsConfig, provider: SpeechProviderEntry | null): FieldSpec[] {
  const runsCommand = (draft: FormValues) => draft.kind !== "openai_speech";
  const callsApi = (draft: FormValues) => draft.kind === "openai_speech";
  const secret = provider?.api_key;
  const processManaged = secret?.kind === "env" && secret.origin === "process";
  return [
    {
      key: "kind",
      label: "Kind",
      kind: "select",
      options: () => Object.entries(PROVIDER_KIND_LABELS).map(([value, label]) => ({ value, label })),
    },
    {
      key: "command",
      label: "Command",
      kind: "textarea",
      visible: runsCommand,
      readOnlyReason:
        provider?.command && !fitsLines(provider.command)
          ? "Contains blank or multi-line arguments. Change it in the YAML file."
          : undefined,
      hint: "One argument per line, starting with the program. {voice_file}, {voice}, {output_file} and {text} are filled in.",
    },
    { key: "base_url", label: "Base URL", kind: "text", visible: callsApi, hint: "e.g. http://127.0.0.1:8080/v1" },
    { key: "model", label: "Model", kind: "text", visible: callsApi },
    {
      key: "response_format",
      label: "Audio format",
      kind: "select",
      visible: callsApi,
      options: () => tts.audio_formats.map((format) => ({ value: format, label: format })),
      hint: "Long voice messages from the speak tool can only be joined as wav.",
    },
    {
      key: "api_key",
      label: "API key",
      kind: "secret",
      visible: callsApi,
      secretUnset: !secret?.configured,
      readOnlyReason: processManaged ? `Set by the process environment (${secret.ref}). Change it there.` : undefined,
      hint: processManaged ? undefined : "A new key is stored in .env; the YAML keeps only a reference.",
    },
    { key: "timeout_secs", label: "Timeout (seconds)", kind: "number", min: 1 },
    {
      key: "idle_timeout_secs",
      label: "Stop when idle (seconds)",
      kind: "number",
      min: 1,
      visible: (draft) => draft.kind === "worker",
    },
    {
      key: "options",
      label: "Options",
      kind: "textarea",
      nullable: true,
      placeholder: () => "{}",
      validate: (value) => (parseOptions(String(value ?? "")) === null ? "Enter a JSON object" : null),
      hint: "A JSON object passed to the engine as is.",
    },
  ];
}

export function speechProviderTarget(tts: SpeechTtsConfig, provider: SpeechProviderEntry): EditTarget {
  const values = providerValues(tts, provider);
  return {
    target: { kind: "speech" },
    values,
    specs: providerSpecs(tts, provider),
    validateAll: true,
    toPatch: (changes) => ({
      providers: {
        [provider.id]: providerDefinition(
          { ...values, ...changes },
          changes.command === undefined ? provider.command : undefined,
        ),
      },
    }),
  };
}

export function newSpeechProviderTarget(tts: SpeechTtsConfig): EditTarget {
  const values: FormValues = { id: "", ...providerValues(tts, null) };
  const taken = new Set(tts.providers.map((provider) => provider.id));
  const normalize = (id: unknown) => String(id).trim().toLowerCase();
  return {
    target: { kind: "speech" },
    values,
    specs: [
      {
        key: "id",
        label: "ID",
        kind: "text",
        validate: (value) => (taken.has(normalize(value)) ? "A provider with this ID already exists" : null),
      },
      ...providerSpecs(tts, null),
    ],
    validateAll: true,
    toPatch: (changes) => {
      const merged = { ...values, ...changes };
      return { providers: { [normalize(merged.id)]: providerDefinition(merged) } };
    },
  };
}

/** Removes one provider, clearing the default when it pointed there. */
export function removeProviderPatch(tts: SpeechTtsConfig, id: string): Record<string, unknown> {
  return {
    providers: { [id]: null },
    ...(tts.default_provider === id ? { default_provider: null } : {}),
  };
}

/** The voice part of an agent's edit form. */
export function voiceFields(config: RuntimeConfig, agent: AgentConfigEntry): { values: FormValues; specs: FieldSpec[] } {
  const voice = agent.voice;
  const tts = config.speech.tts;
  const mode = (draft: FormValues) => draft.voice_mode as string;
  const missingFile = (draft: FormValues) => {
    const file = String(draft.voice_file ?? "").trim();
    return file !== "" && !agent.available_voice_files.includes(file)
      ? `Not found in agents/${agent.id}/voice/. Speech fails until the file is there.`
      : null;
  };
  return {
    values: {
      voice_mode: voice?.file != null ? "file" : voice?.preset != null ? "preset" : "none",
      voice_file: voice?.file ?? "",
      voice_preset: voice?.preset ?? "",
      voice_provider: voice?.provider ?? null,
    },
    specs: [
      {
        key: "voice_mode",
        label: "Voice",
        kind: "select",
        options: () => [
          { value: "none", label: "None" },
          { value: "file", label: "File" },
          { value: "preset", label: "Preset" },
        ],
      },
      {
        key: "voice_file",
        label: "Voice file",
        kind: "text",
        visible: (draft) => mode(draft) === "file",
        options: () => agent.available_voice_files.map((file) => ({ value: file, label: file })),
        validate: (value) =>
          /[/\\]|\.\.|^\./.test(String(value).trim()) ? "Enter a file name without a path" : null,
        warning: missingFile,
        hint: `A file in agents/${agent.id}/voice/.`,
      },
      {
        key: "voice_preset",
        label: "Voice preset",
        kind: "text",
        visible: (draft) => mode(draft) === "preset",
      },
      {
        key: "voice_provider",
        label: "Voice provider",
        kind: "select",
        nullable: true,
        visible: (draft) => mode(draft) !== "none",
        options: () => tts.providers.map((provider) => ({ value: provider.id, label: provider.id })),
        placeholder: () => (tts.default_provider ? `default, ${tts.default_provider}` : "no default provider"),
      },
    ],
  };
}

/** Folds the voice fields into the `voice` object, which the server replaces as a whole. */
export function agentPatch(values: FormValues, changes: FormValues): Record<string, unknown> {
  const { voice_mode, voice_file, voice_preset, voice_provider, ...rest } = changes;
  if ([voice_mode, voice_file, voice_preset, voice_provider].every((value) => value === undefined)) return rest;
  const merged = { ...values, ...changes };
  if (merged.voice_mode === "none") return { ...rest, voice: null };
  const source =
    merged.voice_mode === "file"
      ? { file: (merged.voice_file as string).trim() }
      : { preset: (merged.voice_preset as string).trim() };
  const provider = merged.voice_provider as string | null;
  return { ...rest, voice: { ...source, ...(provider ? { provider } : {}) } };
}
