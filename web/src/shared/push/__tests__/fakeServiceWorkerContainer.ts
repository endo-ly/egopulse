import { vi } from "vitest";

/** In-memory `ServiceWorkerContainer` that delivers worker messages to the page. */
export function createFakeServiceWorkerContainer() {
  const listeners = new Set<(event: MessageEvent) => void>();
  const container = {
    addEventListener: vi.fn((type: string, listener: (event: MessageEvent) => void) => {
      if (type === "message") listeners.add(listener);
    }),
    removeEventListener: vi.fn((type: string, listener: (event: MessageEvent) => void) => {
      if (type === "message") listeners.delete(listener);
    }),
  } as unknown as ServiceWorkerContainer;
  return {
    container,
    dispatch: (data: unknown, ports: { postMessage: (data: unknown) => void }[] = []) => {
      for (const listener of [...listeners]) {
        listener({ data, ports } as unknown as MessageEvent);
      }
    },
    listenerCount: () => listeners.size,
  };
}
