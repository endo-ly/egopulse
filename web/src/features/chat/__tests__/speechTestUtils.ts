import { vi } from "vitest";

/** A decoded chunk whose length tells the tests which response it came from. */
export interface FakeBuffer {
  duration: number;
}

export class FakeSource {
  buffer: FakeBuffer | null = null;
  onended: (() => void) | null = null;
  startedAt: number | null = null;
  stopped = false;

  connect() {}

  start(at: number) {
    this.startedAt = at;
  }

  stop() {
    this.stopped = true;
    this.finish();
  }

  /** The browser reports the end of a source, played out or stopped. */
  finish() {
    this.onended?.();
  }
}

export class FakeAudioContext {
  static instances: FakeAudioContext[] = [];
  /** Replaces the decoder of every context created afterwards. */
  static decode: (bytes: ArrayBuffer) => Promise<FakeBuffer> = async (bytes) => ({ duration: bytes.byteLength });

  state = "suspended";
  currentTime = 0;
  destination = {};
  sources: FakeSource[] = [];
  resume = vi.fn(async () => {
    this.state = "running";
  });
  close = vi.fn(async () => {
    this.state = "closed";
  });
  decodeAudioData = vi.fn((bytes: ArrayBuffer) => FakeAudioContext.decode(bytes));

  constructor() {
    FakeAudioContext.instances.push(this);
  }

  createBufferSource() {
    const source = new FakeSource();
    this.sources.push(source);
    return source;
  }
}

export interface SpeechRequest {
  url: string;
  signal: AbortSignal;
  respond: (body: unknown, status?: number) => void;
}

/**
 * Holds every speech request open until the test answers it. Aborting rejects
 * it, as `fetch` does.
 */
export function stubSpeechApi() {
  FakeAudioContext.instances = [];
  FakeAudioContext.decode = async (bytes) => ({ duration: bytes.byteLength });
  vi.stubGlobal("AudioContext", FakeAudioContext);
  const requests: SpeechRequest[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn((url: string, init: RequestInit) => {
      return new Promise((resolve, reject) => {
        const signal = init.signal as AbortSignal;
        signal.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
        requests.push({
          url,
          signal,
          respond: (body, status = 200) =>
            resolve({
              ok: status < 400,
              status,
              json: async () => body,
              // The chunk's byte length becomes its duration in seconds.
              blob: async () => ({ arrayBuffer: async () => new ArrayBuffer(body as number) }),
            }),
        });
      });
    }),
  );
  return requests;
}

export function plan(chunks: number) {
  return {
    ok: true,
    plan_id: "sp_1",
    agent_id: "lyre",
    chunks: Array.from({ length: chunks }, (_, index) => ({
      index,
      asset_key: `key-${index}`,
      ready: false,
      url: `/api/speech/plans/sp_1/chunks/${index}`,
    })),
  };
}
