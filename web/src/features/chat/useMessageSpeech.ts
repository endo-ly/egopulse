import { useCallback, useSyncExternalStore } from "react";

import { createMessageSpeechPlan, fetchSpeechChunk } from "../../shared/api/speech";

export type SpeechStatus = "idle" | "loading" | "playing" | "error";

export interface SpeechPlaybackState {
  activeMessageId: string | null;
  status: SpeechStatus;
  chunkIndex: number;
  chunkTotal: number;
  errorMessage: string | null;
}

const IDLE: SpeechPlaybackState = {
  activeMessageId: null,
  status: "idle",
  chunkIndex: 0,
  chunkTotal: 0,
  errorMessage: null,
};

/** One play request. Only the newest one may write state or make sound. */
interface Playback {
  messageId: string;
  abort: AbortController;
  sources: Set<AudioBufferSourceNode>;
}

interface ScheduledChunk {
  /** Context time at which the next chunk has to start. */
  endsAt: number;
  ended: Promise<void>;
}

// Browsers cap the number of live AudioContexts, so the whole app shares one.
let sharedContext: AudioContext | null = null;
let current: Playback | null = null;
let state = IDLE;
const listeners = new Set<() => void>();

function publish(next: SpeechPlaybackState): void {
  state = next;
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** Must run inside a user gesture, or the browser keeps the context silent. */
function ensureContext(): { context: AudioContext; resumed: Promise<void> } {
  if (!sharedContext || sharedContext.state === "closed") sharedContext = new AudioContext();
  const context = sharedContext;
  const resumed = context.state === "running" ? Promise.resolve() : context.resume();
  return { context, resumed };
}

function silence(playback: Playback): void {
  playback.abort.abort();
  for (const source of playback.sources) source.stop();
  playback.sources.clear();
}

/** Stops whatever is loading or playing and cancels its requests. */
export function stopSpeech(): void {
  if (current) silence(current);
  current = null;
  if (state !== IDLE) publish(IDLE);
}

/** Stops playback and frees the shared AudioContext; a later play creates a new one. */
export function releaseSpeechAudio(): void {
  stopSpeech();
  const context = sharedContext;
  sharedContext = null;
  if (context && context.state !== "closed") {
    context.close().catch((error: unknown) => console.warn("failed to close audio context", error));
  }
}

const ERROR_TEXT: Record<string, string> = {
  message_not_found: "This message is no longer available.",
  message_not_speakable: "This message can't be read aloud.",
  voice_not_configured: "No voice is configured for this agent.",
  voice_file_not_found: "The voice file for this agent is missing.",
  no_speakable_text: "There is no text to read aloud.",
  speech_timeout: "Speech synthesis took too long.",
  speech_provider_failed: "The speech engine failed.",
  speech_plan_not_found: "Playback expired. Press Play to start again.",
};

function errorText(error: unknown): string {
  const message = error instanceof Error ? error.message : String(error);
  return ERROR_TEXT[message] ?? `Playback failed: ${message}`;
}

function schedule(context: AudioContext, playback: Playback, buffer: AudioBuffer, startAt: number): ScheduledChunk {
  const source = context.createBufferSource();
  source.buffer = buffer;
  source.connect(context.destination);
  const ended = new Promise<void>((resolve) => {
    source.onended = () => {
      playback.sources.delete(source);
      resolve();
    };
  });
  // A late chunk starts immediately; an early one waits for its predecessor.
  const at = Math.max(startAt, context.currentTime);
  playback.sources.add(source);
  source.start(at);
  return { endsAt: at + buffer.duration, ended };
}

async function run(
  playback: Playback,
  context: AudioContext,
  resumed: Promise<void>,
  chatId: number,
  authToken: string,
): Promise<void> {
  const { signal } = playback.abort;
  const { messageId } = playback;
  try {
    await resumed;
    if (signal.aborted) return;
    const { chunks } = await createMessageSpeechPlan(chatId, messageId, authToken, signal);
    if (signal.aborted) return;
    if (chunks.length === 0) throw new Error("no_speakable_text");
    const chunkTotal = chunks.length;
    publish({ activeMessageId: messageId, status: "loading", chunkIndex: 0, chunkTotal, errorMessage: null });

    const load = async (index: number) => {
      const bytes = await fetchSpeechChunk(chunks[index].url, authToken, signal);
      return context.decodeAudioData(bytes);
    };

    const first = await load(0);
    if (signal.aborted) return;
    let playing = schedule(context, playback, first, 0);
    publish({ activeMessageId: messageId, status: "playing", chunkIndex: 0, chunkTotal, errorMessage: null });

    // While one chunk plays, the next is fetched and scheduled on the audio
    // clock, so there is no gap between them.
    for (let index = 1; index < chunkTotal; index += 1) {
      let buffer: AudioBuffer;
      try {
        buffer = await load(index);
      } catch (error) {
        // The failure surfaces when playback reaches the missing chunk.
        await playing.ended;
        throw error;
      }
      if (signal.aborted) return;
      const next = schedule(context, playback, buffer, playing.endsAt);
      await playing.ended;
      if (signal.aborted) return;
      playing = next;
      publish({ activeMessageId: messageId, status: "playing", chunkIndex: index, chunkTotal, errorMessage: null });
    }

    await playing.ended;
    if (signal.aborted) return;
    current = null;
    publish(IDLE);
  } catch (error) {
    // A stopped playback fails with AbortError or whatever it was waiting on.
    if (signal.aborted) return;
    silence(playback);
    current = null;
    publish({ ...IDLE, activeMessageId: messageId, status: "error", errorMessage: errorText(error) });
  }
}

/** Reads one message aloud, replacing any other playback. */
function playSpeech(chatId: number, messageId: string, authToken: string): void {
  stopSpeech();
  const playback: Playback = { messageId, abort: new AbortController(), sources: new Set() };
  current = playback;
  publish({ ...IDLE, activeMessageId: messageId, status: "loading" });
  try {
    const { context, resumed } = ensureContext();
    void run(playback, context, resumed, chatId, authToken);
  } catch (error) {
    current = null;
    publish({ ...IDLE, activeMessageId: messageId, status: "error", errorMessage: errorText(error) });
  }
}

/** Playback of one message. Re-renders only when that message's playback changes. */
export function useMessageSpeech(messageId: string) {
  const playback = useSyncExternalStore(subscribe, () =>
    state.activeMessageId === messageId ? state : IDLE,
  );
  const play = useCallback(
    (chatId: number, authToken: string) => playSpeech(chatId, messageId, authToken),
    [messageId],
  );
  return { playback, play, stop: stopSpeech };
}
