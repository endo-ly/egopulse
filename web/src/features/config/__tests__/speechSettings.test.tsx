import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { RuntimeConfig, SpeechProviderEntry } from "../../../shared/api/config";
import { ConfigPanel } from "../ConfigPanel";
import { sectionSummary } from "../configSections";
import { runtimeConfig, stubConfigApi } from "./configTestUtils";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

const provider = (overrides: Partial<SpeechProviderEntry> & { id: string }): SpeechProviderEntry => ({
  kind: "command",
  command: ["say", "--voice", "{voice_file}"],
  timeout_secs: 60,
  options: {},
  used_by: [],
  ...overrides,
});

function speechConfig(providers: SpeechProviderEntry[], defaultProvider: string | null = null): RuntimeConfig {
  const config = runtimeConfig();
  config.speech.tts = { ...config.speech.tts, enabled: true, default_provider: defaultProvider, providers };
  return config;
}

let token = 0;

/** Renders the Config page and returns the bodies of the PATCH requests it sends. */
async function renderConfig(config: RuntimeConfig) {
  Element.prototype.scrollIntoView = vi.fn();
  stubConfigApi({ config });
  const serve = fetch;
  const patches: { path: string; body: Record<string, unknown> }[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn((input: string, init?: RequestInit) => {
      if (init?.method !== "PATCH") return serve(input, init);
      patches.push({ path: input, body: JSON.parse(String(init.body)) });
      // A successful PATCH answers with the whole config.
      return serve("/api/config");
    }),
  );
  token += 1;
  render(
    <ConfigPanel
      authToken={`speech-${token}`}
      section="general"
      activeSection={null}
      onSelectSection={vi.fn()}
      onActiveSectionChange={vi.fn()}
      onOpenPulse={vi.fn()}
    />,
  );
  await screen.findByRole("heading", { level: 2, name: "Speech" });
  return patches;
}

function card(title: RegExp): HTMLElement {
  return screen.getByRole("heading", { level: 3, name: title }).closest(".config-card") as HTMLElement;
}

function edit(title: RegExp) {
  fireEvent.click(within(card(title)).getByRole("button", { name: "Edit" }));
  return within(card(title));
}

const type = (element: HTMLElement, value: string) => fireEvent.change(element, { target: { value } });

async function save(patches: { path: string; body: Record<string, unknown> }[]) {
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(patches).toHaveLength(1));
  const { expected_fingerprint: fingerprint, ...changes } = patches[0].body;
  expect(fingerprint).toBe("fingerprint");
  return { path: patches[0].path, changes };
}

const saveButton = () => screen.getByRole("button", { name: "Save" }) as HTMLButtonElement;

describe("speech settings", () => {
  it("summarizes_the_section_by_what_is_configured", () => {
    // Arrange
    const off = runtimeConfig();
    const empty = speechConfig([]);
    const ready = speechConfig([provider({ id: "a" }), provider({ id: "b" })], "b");

    // Act
    const summaries = [off, empty, ready].map((config) => sectionSummary("speech", config, null, { kind: "not-subscribed", busy: null }));

    // Assert
    expect(summaries).toEqual([
      { text: "Off" },
      { text: "No providers", tone: "warning" },
      { text: "2 providers, default b" },
    ]);
  });

  it("turns_speech_on_with_the_changed_settings", async () => {
    // Arrange
    const patches = await renderConfig(runtimeConfig());
    const form = edit(/^Text to speech$/);
    expect(form.queryByLabelText("Chunk length")).toBeNull();

    // Act
    fireEvent.click(form.getByLabelText("Text to speech"));
    type(form.getByLabelText("Audio cache (MiB)"), "64");

    // Assert
    expect(await save(patches)).toEqual({
      path: "/api/config/speech/tts",
      changes: { enabled: true, cache_max_bytes: 64 * 1024 * 1024 },
    });
  });

  it("warns_that_turning_speech_off_deletes_the_providers_and_sends_nothing_else", async () => {
    // Arrange
    const patches = await renderConfig(speechConfig([provider({ id: "a" }), provider({ id: "b" })]));
    const form = edit(/^Text to speech$/);
    type(form.getByLabelText("Parallel syntheses"), "3");

    // Act
    fireEvent.click(form.getByLabelText("Text to speech"));

    // Assert
    expect(form.getByRole("status").textContent).toBe(
      "Saving removes the speech settings and all 2 provider definitions.",
    );
    expect((await save(patches)).changes).toEqual({ enabled: false });
  });

  it.each([
    ["Chunk length", "19", "At least 20"],
    ["Chunk length", "4097", "At most 4096"],
    ["Parallel syntheses", "1.5", "Enter a whole number"],
  ])("rejects_%s_of_%s", async (label, value, message) => {
    // Arrange
    await renderConfig(speechConfig([]));
    const form = edit(/^Text to speech$/);

    // Act
    type(form.getByLabelText(label), value);

    // Assert
    expect(form.getByText(message)).toBeTruthy();
    expect(saveButton().disabled).toBe(true);
  });

  it("uses_the_limits_reported_by_the_api", async () => {
    // Arrange
    const config = speechConfig([]);
    config.speech.tts.max_concurrency = 2;
    config.speech.tts.max_chunk_chars = 10;
    config.speech.tts.cache_max_bytes = 2 * 1024 * 1024;
    config.speech.tts.limits = {
      max_concurrency: { min: 2, max: 4 },
      max_chunk_chars: { min: 10, max: 12 },
      cache_max_bytes: { min: 2 * 1024 * 1024 },
    };
    await renderConfig(config);
    const form = edit(/^Text to speech$/);

    // Act
    type(form.getByLabelText("Parallel syntheses"), "5");
    type(form.getByLabelText("Chunk length"), "13");
    type(form.getByLabelText("Audio cache (MiB)"), "1");

    // Assert
    expect(form.getByText("At most 4")).toBeTruthy();
    expect(form.getByText("At most 12")).toBeTruthy();
    expect(form.getByText("At least 2")).toBeTruthy();
    expect(saveButton().disabled).toBe(true);
  });

  it("adds_a_provider_with_the_fields_of_its_kind", async () => {
    // Arrange
    const patches = await renderConfig(speechConfig([provider({ id: "taken" })]));
    fireEvent.click(screen.getByRole("button", { name: "Add provider" }));
    const form = within(card(/New speech provider/));
    type(form.getByLabelText("ID"), "Taken");
    expect(form.getByText("A provider with this ID already exists")).toBeTruthy();
    expect(saveButton().disabled).toBe(true);

    // Act
    type(form.getByLabelText("ID"), "Cloud");
    type(form.getByLabelText("Kind"), "openai_speech");
    type(form.getByLabelText("Base URL"), "http://localhost:8080/v1");
    type(form.getByLabelText("Model"), "tts-1");
    type(form.getByLabelText("Options"), "[1]");
    expect(form.getByText("Enter a JSON object")).toBeTruthy();
    expect(saveButton().disabled).toBe(true);
    type(form.getByLabelText("Options"), '{"speed": 1.2}');
    fireEvent.click(form.getByRole("button", { name: "Set key" }));
    type(card(/New speech provider/).querySelector('input[type="password"]') as HTMLElement, "sk-test");

    // Assert
    expect((await save(patches)).changes).toEqual({
      providers: {
        cloud: {
          kind: "openai_speech",
          base_url: "http://localhost:8080/v1",
          model: "tts-1",
          response_format: "wav",
          timeout_secs: 60,
          options: { speed: 1.2 },
          api_key: { action: "replace", value: "sk-test" },
        },
      },
    });
  });

  it("starts_a_new_provider_from_the_defaults_and_formats_the_server_reports", async () => {
    // Arrange
    const config = speechConfig([]);
    config.speech.tts.defaults = { timeout_secs: 45, idle_timeout_secs: 90, response_format: "flac" };
    config.speech.tts.audio_formats = ["flac", "opus"];
    await renderConfig(config);

    // Act
    fireEvent.click(screen.getByRole("button", { name: "Add provider" }));
    const form = within(card(/New speech provider/));

    // Assert
    expect((form.getByLabelText("Timeout (seconds)") as HTMLInputElement).value).toBe("45");
    type(form.getByLabelText("Kind"), "worker");
    expect((form.getByLabelText("Stop when idle (seconds)") as HTMLInputElement).value).toBe("90");
    type(form.getByLabelText("Kind"), "openai_speech");
    const format = form.getByLabelText("Audio format") as HTMLSelectElement;
    expect(format.value).toBe("flac");
    expect([...format.options].map((option) => option.value)).toEqual(["flac", "opus"]);
  });

  it("replaces_a_whole_definition_keeping_the_untouched_fields", async () => {
    // Arrange
    const patches = await renderConfig(speechConfig([provider({ id: "local", options: { seed: 1 } })]));
    const form = edit(/local/);

    // Act
    type(form.getByLabelText("Kind"), "worker");
    type(form.getByLabelText("Command"), "tts\n--model\n/models/my voice.gguf\n\n");

    // Assert
    expect((await save(patches)).changes).toEqual({
      providers: {
        local: {
          kind: "worker",
          command: ["tts", "--model", "/models/my voice.gguf"],
          timeout_secs: 60,
          idle_timeout_secs: 300,
          options: { seed: 1 },
        },
      },
    });
  });

  it("keeps_a_command_the_form_cannot_show_when_another_field_changes", async () => {
    // Arrange
    const command = ["sh", "-c", "read text\nsay \"$text\"", ""];
    const patches = await renderConfig(speechConfig([provider({ id: "script", command })]));
    const form = edit(/script/);
    expect(form.queryByRole("textbox", { name: "Command" })).toBeNull();

    // Act
    type(form.getByLabelText("Timeout (seconds)"), "90");

    // Assert
    expect((await save(patches)).changes).toEqual({
      providers: { script: { kind: "command", command, timeout_secs: 90, options: {} } },
    });
  });

  it("explains_why_a_provider_in_use_cannot_be_removed", async () => {
    // Arrange / Act
    await renderConfig(speechConfig([provider({ id: "used", used_by: ["lyre"] })]));

    // Assert
    expect(within(card(/used/)).queryByRole("button", { name: "Remove used" })).toBeNull();
    expect(within(card(/used/)).getByText(/Cannot be removed while used by Lyre/)).toBeTruthy();
    const form = edit(/^Text to speech$/);
    expect(form.queryByRole("checkbox")).toBeNull();
    expect(form.getByText(/lyre uses used/)).toBeTruthy();
  });

  it("clears_the_default_when_the_default_provider_is_removed", async () => {
    // Arrange
    const patches = await renderConfig(speechConfig([provider({ id: "a" })], "a"));

    // Act
    fireEvent.click(screen.getByRole("button", { name: "Remove a" }));
    fireEvent.click(screen.getByRole("button", { name: "Confirm removal" }));

    // Assert
    await waitFor(() => expect(patches).toHaveLength(1));
    expect(patches[0].body).toEqual({
      expected_fingerprint: "fingerprint",
      providers: { a: null },
      default_provider: null,
    });
  });
});

describe("agent voice", () => {
  function voiceConfig(): RuntimeConfig {
    const config = speechConfig([provider({ id: "a" })], "a");
    config.agents[0].voice = {
      file: "gone.gguf",
      preset: null,
      provider: null,
      effective_provider: "a",
      file_exists: false,
    };
    config.agents[0].available_voice_files = ["lyre.gguf"];
    return config;
  }

  it("flags_a_voice_file_that_is_not_there", async () => {
    // Arrange / Act
    await renderConfig(voiceConfig());

    // Assert
    expect(within(card(/Lyre/)).getByText("File missing")).toBeTruthy();
    const form = edit(/Lyre/);
    expect(form.getByRole("status").textContent).toContain("Not found in agents/lyre/voice/");
  });

  it("sends_the_voice_as_one_object_with_only_the_chosen_source", async () => {
    // Arrange
    const patches = await renderConfig(voiceConfig());
    const form = edit(/Lyre/);

    // Act
    type(form.getByLabelText("Voice"), "preset");
    expect(form.queryByLabelText("Voice file")).toBeNull();
    expect(saveButton().disabled).toBe(true);
    type(form.getByLabelText("Voice preset"), " alloy ");
    type(form.getByLabelText("Voice provider"), "a");

    // Assert
    expect(await save(patches)).toEqual({
      path: "/api/config/agents/lyre",
      changes: { voice: { preset: "alloy", provider: "a" } },
    });
  });

  it("removes_the_voice_with_null", async () => {
    // Arrange
    const patches = await renderConfig(voiceConfig());

    // Act
    type(edit(/Lyre/).getByLabelText("Voice"), "none");

    // Assert
    expect((await save(patches)).changes).toEqual({ voice: null });
  });

  it("leaves_the_voice_out_when_only_other_fields_change", async () => {
    // Arrange
    const patches = await renderConfig(voiceConfig());

    // Act
    type(edit(/Lyre/).getByLabelText("Name"), "Lyra");

    // Assert
    expect((await save(patches)).changes).toEqual({ label: "Lyra" });
  });

  it("rejects_a_voice_file_given_as_a_path", async () => {
    // Arrange
    await renderConfig(voiceConfig());
    const form = edit(/Lyre/);

    // Act
    type(form.getByLabelText("Voice file"), "../secret.gguf");

    // Assert
    expect(form.getByText("Enter a file name without a path")).toBeTruthy();
    expect(saveButton().disabled).toBe(true);
  });
});
