import { apiFetch, apiFetchBlob } from "./client";

/** One synthesizable piece of a message, fetched in order. */
export interface SpeechChunk {
  index: number;
  asset_key: string;
  /** Whether the server already holds the audio. */
  ready: boolean;
  url: string;
}

export interface SpeechPlanResponse {
  ok: boolean;
  plan_id: string;
  agent_id: string;
  chunks: SpeechChunk[];
}

/** Plans the chunks that read one saved message aloud. */
export function createMessageSpeechPlan(
  chatId: number,
  messageId: string,
  authToken: string,
  signal?: AbortSignal,
): Promise<SpeechPlanResponse> {
  return apiFetch<SpeechPlanResponse>(
    `/api/sessions/${chatId}/messages/${encodeURIComponent(messageId)}/speech`,
    authToken,
    { method: "POST", signal },
  );
}

/** Synthesizes (or loads) one chunk; aborting also cancels the synthesis. */
export async function fetchSpeechChunk(
  url: string,
  authToken: string,
  signal?: AbortSignal,
): Promise<ArrayBuffer> {
  const blob = await apiFetchBlob(url, authToken, signal);
  return blob.arrayBuffer();
}
