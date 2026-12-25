import { afterEach, describe, expect, it, vi } from "vitest";

import { createBrowserPlatform } from "../platform";

function stubServiceWorker(container: unknown) {
  Object.defineProperty(globalThis.navigator, "serviceWorker", {
    configurable: true,
    value: container,
  });
}

function fakeSubscription(options: {
  endpoint?: string;
  keys?: { p256dh: string; auth: string };
  serverKey?: Uint8Array | null;
}) {
  const endpoint = options.endpoint ?? "https://push.example/sub";
  const keys = options.keys ?? { p256dh: "p256dh-key", auth: "auth-key" };
  const serverKey = options.serverKey ?? null;
  return {
    endpoint,
    options: {
      applicationServerKey: serverKey
        ? serverKey.buffer.slice(
            serverKey.byteOffset,
            serverKey.byteOffset + serverKey.byteLength,
          )
        : null,
    },
    toJSON: vi.fn(() => ({ endpoint, keys })),
    unsubscribe: vi.fn(async () => true),
  } as unknown as PushSubscription & {
    toJSON: ReturnType<typeof vi.fn>;
    unsubscribe: ReturnType<typeof vi.fn>;
  };
}

afterEach(() => {
  Reflect.deleteProperty(globalThis.navigator, "serviceWorker");
  vi.restoreAllMocks();
});

describe("browser push platform", () => {
  it("resolves_no_subscription_without_waiting_for_a_missing_service_worker", async () => {
    // Arrange: no SW has ever been registered for this origin.
    const container = {
      getRegistration: vi.fn(async () => undefined),
    };
    Object.defineProperty(container, "ready", {
      get() {
        throw new Error("ready must not be awaited when no registration exists");
      },
    });
    stubServiceWorker(container);
    const platform = createBrowserPlatform();

    // Act
    const subscription = await platform.getSubscription();

    // Assert
    expect(subscription).toBeNull();
    expect(container.getRegistration).toHaveBeenCalledTimes(1);
  });

  it("returns_the_subscription_endpoint_and_base64url_keys_from_toJSON", async () => {
    // Arrange
    const serverKey = new Uint8Array([1, 2, 3]);
    const raw = fakeSubscription({
      endpoint: "https://push.example/current",
      keys: { p256dh: "p256dh-b64", auth: "auth-b64" },
      serverKey,
    });
    const registration = {
      pushManager: { getSubscription: vi.fn(async () => raw) },
    };
    const container = {
      getRegistration: vi.fn(async () => registration),
    };
    stubServiceWorker(container);
    const platform = createBrowserPlatform();

    // Act
    const handle = await platform.getSubscription();

    // Assert
    expect(handle).not.toBeNull();
    expect(handle?.endpoint).toBe("https://push.example/current");
    expect(handle?.keys).toEqual({ p256dh: "p256dh-b64", auth: "auth-b64" });
    expect(Array.from(handle?.applicationServerKey ?? [])).toEqual([1, 2, 3]);
    await handle?.unsubscribe();
    expect(raw.unsubscribe).toHaveBeenCalledTimes(1);
  });

  it("registers_a_worker_before_waiting_for_ready_when_subscribing", async () => {
    // Arrange
    let registered = false;
    const raw = fakeSubscription({ endpoint: "https://push.example/new" });
    const subscribe = vi.fn(
      async (_options: {
        userVisibleOnly?: boolean;
        applicationServerKey?: BufferSource | null;
      }) => raw,
    );
    const registration = {
      pushManager: { subscribe },
    };
    const container = {
      getRegistration: vi.fn(async () => undefined),
      register: vi.fn(async () => {
        registered = true;
        return registration;
      }),
    };
    let readyReads = 0;
    Object.defineProperty(container, "ready", {
      get() {
        if (!registered) throw new Error("ready was read before registering");
        readyReads += 1;
        return Promise.resolve(registration);
      },
    });
    stubServiceWorker(container);
    const platform = createBrowserPlatform();
    const key = new Uint8Array([4, 5, 6]);

    // Act
    const handle = await platform.subscribe(key);

    // Assert
    expect(container.register).toHaveBeenCalledWith("/sw.js");
    expect(readyReads).toBe(1);
    const options = subscribe.mock.calls[0][0];
    expect(options.userVisibleOnly).toBe(true);
    expect(Array.from(options.applicationServerKey as Uint8Array)).toEqual([4, 5, 6]);
    expect(handle.endpoint).toBe("https://push.example/new");
  });
});
