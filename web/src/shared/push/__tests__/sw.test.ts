import { describe, expect, it, vi, type Mock } from "vitest";

import swSource from "../../../../public/sw.js?raw";

class FakePort {
  onmessage: ((event: { data: unknown }) => void) | null = null;
  closed = false;
  peer: FakePort | null = null;

  postMessage(data: unknown): void {
    this.peer?.onmessage?.({ data });
  }

  close(): void {
    this.closed = true;
  }
}

class FakeMessageChannel {
  port1 = new FakePort();
  port2 = new FakePort();

  constructor() {
    this.port1.peer = this.port2;
    this.port2.peer = this.port1;
  }
}

interface FakeClient {
  visibilityState: "visible" | "hidden";
  focused: boolean;
  autoReply: boolean;
  reply: { chat_id: number | null };
  messages: unknown[];
  transferredPorts: FakePort[];
  postMessage: Mock;
  focus: Mock<() => Promise<void>>;
}

interface SwEvent {
  waitUntil(waiter: Promise<unknown>): void;
}

interface SwEnvironment {
  listeners: Map<string, ((event: SwEvent) => void)[]>;
  showNotification: Mock;
  clients: {
    matchAll: Mock;
    claim: Mock<() => Promise<void>>;
    openWindow: Mock<(url: string) => Promise<null>>;
  };
  skipWaiting: Mock<() => Promise<void>>;
  timers: { fn: () => void; ms: number; cleared: boolean }[];
  fire: (type: string, event: Record<string, unknown>) => Promise<void>;
  flushMicrotasks: () => Promise<void>;
  runScheduledTimer: () => void;
}

function makeClient(
  options: {
    visible?: boolean;
    focused?: boolean;
    autoReply?: boolean;
    chatId?: number | null;
  } = {},
): FakeClient {
  const client: FakeClient = {
    visibilityState: options.visible === false ? "hidden" : "visible",
    focused: options.focused ?? false,
    autoReply: options.autoReply ?? true,
    reply: { chat_id: options.chatId ?? null },
    messages: [],
    transferredPorts: [],
    postMessage: vi.fn(),
    focus: vi.fn(async () => {}),
  };
  client.postMessage = vi.fn((message: unknown, transfer?: FakePort[]) => {
    client.messages.push(message);
    if (transfer?.[0]) {
      client.transferredPorts.push(transfer[0]);
      if (client.autoReply) transfer[0].postMessage(client.reply);
    }
  });
  return client;
}

function loadSw(clients: FakeClient[] = []): SwEnvironment {
  const listeners = new Map<string, ((event: SwEvent) => void)[]>();
  const operations: { fn: () => void; ms: number; cleared: boolean }[] = [];
  let nextTimer = 1;
  const timerIds = new Map<number, { fn: () => void; ms: number; cleared: boolean }>();

  const showNotification = vi.fn(async () => {});
  const clientsApi = {
    matchAll: vi.fn(async () => clients),
    claim: vi.fn(async () => {}),
    openWindow: vi.fn(async (_url: string) => null),
  };
  const skipWaiting = vi.fn(async () => {});
  const self = {
    addEventListener: (type: string, handler: (event: SwEvent) => void) => {
      const existing = listeners.get(type) ?? [];
      existing.push(handler);
      listeners.set(type, existing);
    },
    skipWaiting,
    registration: { showNotification },
    clients: clientsApi,
    location: { origin: "https://app.example" },
  };

  const fakeSetTimeout = (fn: () => void, ms: number) => {
    const id = nextTimer;
    nextTimer += 1;
    const timer = { fn, ms, cleared: false };
    timerIds.set(id, timer);
    operations.push(timer);
    return id;
  };
  const fakeClearTimeout = (id: number) => {
    const timer = timerIds.get(id);
    if (timer) timer.cleared = true;
  };
  const runServiceWorker = new Function(
    "self",
    "URL",
    "MessageChannel",
    "setTimeout",
    "clearTimeout",
    swSource,
  );
  runServiceWorker(self, URL, FakeMessageChannel, fakeSetTimeout, fakeClearTimeout);

  const fire = async (type: string, event: Record<string, unknown>) => {
    const waits: Promise<unknown>[] = [];
    for (const handler of listeners.get(type) ?? []) {
      handler({
        ...event,
        waitUntil: (waiter: Promise<unknown>) => {
          waits.push(Promise.resolve(waiter));
        },
      } as SwEvent);
    }
    await Promise.all(waits);
  };

  const flushMicrotasks = async () => {
    for (let index = 0; index < 20; index += 1) await Promise.resolve();
  };

  return {
    listeners,
    showNotification,
    clients: clientsApi,
    skipWaiting,
    timers: operations,
    fire,
    flushMicrotasks,
    runScheduledTimer: () => {
      const timer = operations.find((entry) => !entry.cleared && entry.ms === 500);
      if (!timer) throw new Error("no 500ms timer scheduled");
      timer.cleared = true;
      timer.fn();
    },
  };
}

function pushEvent(data: { json: () => unknown } | null) {
  return { data };
}

describe("Service Worker push handling", () => {
  it("activates_immediately_and_has_no_fetch_or_subscription_change_handler", async () => {
    // Arrange
    const env = loadSw();

    // Act
    await env.fire("install", {});
    await env.fire("activate", {});

    // Assert
    expect(env.skipWaiting).toHaveBeenCalledTimes(1);
    expect(env.clients.claim).toHaveBeenCalledTimes(1);
    expect(env.listeners.has("fetch")).toBe(false);
    expect(env.listeners.has("pushsubscriptionchange")).toBe(false);
  });

  it("shows_a_valid_notification_with_renotify_and_a_non_empty_tag", async () => {
    // Arrange
    const env = loadSw();

    // Act
    await env.fire(
      "push",
      pushEvent({
        json: () => ({
          title: "Lyre",
          body: "Hello",
          tag: "chat-1",
          path: "/agents/lyre/chat/s/chat:1",
          chat_id: 1,
        }),
      }),
    );

    // Assert
    expect(env.showNotification).toHaveBeenCalledWith("Lyre", {
      body: "Hello",
      tag: "chat-1",
      renotify: true,
      data: { path: "/agents/lyre/chat/s/chat:1", chat_id: 1 },
    });
    expect(env.clients.matchAll).toHaveBeenCalledWith({
      type: "window",
      includeUncontrolled: true,
    });
  });

  it("shows_a_notification_without_chat_id_without_querying_clients", async () => {
    // Arrange
    const env = loadSw();

    // Act
    await env.fire(
      "push",
      pushEvent({
        json: () => ({
          title: "EgoPulse",
          body: "Test notification",
          tag: "egopulse-test",
          path: "/config",
        }),
      }),
    );

    // Assert
    expect(env.showNotification).toHaveBeenCalledWith(
      "EgoPulse",
      expect.objectContaining({
        body: "Test notification",
        tag: "egopulse-test",
        renotify: true,
      }),
    );
    expect(env.clients.matchAll).not.toHaveBeenCalled();
  });

  it.each([
    ["malformed json", pushEvent({ json: () => { throw new SyntaxError("bad json"); } })],
    [
      "missing tag",
      pushEvent({
        json: () => ({ title: "Lyre", body: "Hello", path: "/config" }),
      }),
    ],
    [
      "empty tag",
      pushEvent({
        json: () => ({ title: "Lyre", body: "Hello", tag: "", path: "/config" }),
      }),
    ],
    [
      "empty path",
      pushEvent({
        json: () => ({ title: "Lyre", body: "Hello", tag: "egopulse-test", path: "" }),
      }),
    ],
  ])("shows_a_generic_notification_for_an_invalid_payload (%s)", async (_label, event) => {
    // Arrange
    const env = loadSw();

    // Act
    await env.fire("push", event);

    // Assert
    expect(env.showNotification).toHaveBeenCalledWith("EgoPulse", {
      body: "新しい通知があります",
      tag: "egopulse-generic",
      renotify: true,
      data: { path: "/", chat_id: null },
    });
  });

  it("suppresses_a_notification_when_a_visible_client_displays_the_chat", async () => {
    // Arrange
    const client = makeClient({ chatId: 7 });
    const env = loadSw([client]);

    // Act
    await env.fire(
      "push",
      pushEvent({
        json: () => ({
          title: "Lyre",
          body: "Done",
          tag: "chat-7",
          path: "/agents/lyre/chat/s/chat:7",
          chat_id: 7,
        }),
      }),
    );

    // Assert
    expect(client.messages).toEqual([{ type: "egopulse:active-chat-query" }]);
    expect(env.showNotification).not.toHaveBeenCalled();
  });

  it("shows_a_notification_when_visible_clients_display_another_chat", async () => {
    // Arrange
    const client = makeClient({ chatId: 8 });
    const env = loadSw([client]);

    // Act
    await env.fire(
      "push",
      pushEvent({
        json: () => ({
          title: "Lyre",
          body: "Done",
          tag: "chat-7",
          path: "/agents/lyre/chat/s/chat:7",
          chat_id: 7,
        }),
      }),
    );

    // Assert
    expect(env.showNotification).toHaveBeenCalledTimes(1);
  });

  it("only_queries_visible_clients_when_deciding_to_suppress", async () => {
    // Arrange: the hidden client claims to display the chat, but is not the
    // foreground state of a window.
    const hidden = makeClient({ visible: false, chatId: 7 });
    const env = loadSw([hidden]);

    // Act
    await env.fire(
      "push",
      pushEvent({
        json: () => ({
          title: "Lyre",
          body: "Done",
          tag: "chat-7",
          path: "/agents/lyre/chat/s/chat:7",
          chat_id: 7,
        }),
      }),
    );

    // Assert
    expect(hidden.messages).toEqual([]);
    expect(env.showNotification).toHaveBeenCalledTimes(1);
  });

  it("does_not_cache_the_display_decision_between_events", async () => {
    // Arrange
    const client = makeClient({ chatId: 7 });
    const env = loadSw([client]);
    const payload = {
      title: "Lyre",
      body: "Done",
      tag: "chat-7",
      path: "/agents/lyre/chat/s/chat:7",
      chat_id: 7,
    };

    // Act: first event is suppressed, then the page moves away.
    await env.fire("push", pushEvent({ json: () => payload }));
    client.reply = { chat_id: null };
    await env.fire("push", pushEvent({ json: () => payload }));

    // Assert
    expect(client.messages).toHaveLength(2);
    expect(env.showNotification).toHaveBeenCalledTimes(1);
  });

  it("shows_the_notification_when_the_active_chat_query_times_out", async () => {
    // Arrange
    const client = makeClient({ autoReply: false });
    const env = loadSw([client]);
    let completed = false;

    // Act
    const done = env
      .fire(
        "push",
        pushEvent({
          json: () => ({
            title: "Lyre",
            body: "Done",
            tag: "chat-7",
            path: "/agents/lyre/chat/s/chat:7",
            chat_id: 7,
          }),
        }),
      )
      .then(() => {
        completed = true;
      });
    await env.flushMicrotasks();

    // Assert: it waits for the 500ms response window before deciding.
    const timeout = env.timers.find((timer) => timer.ms === 500);
    expect(timeout).toBeDefined();
    expect(env.showNotification).not.toHaveBeenCalled();
    expect(completed).toBe(false);

    // Act
    env.runScheduledTimer();
    await done;

    // Assert
    expect(env.showNotification).toHaveBeenCalledTimes(1);
  });
});

describe("Service Worker notification clicks", () => {
  it("focuses_an_existing_client_and_asks_the_app_to_navigate", async () => {
    // Arrange
    const client = makeClient();
    const env = loadSw([client]);
    const close = vi.fn();

    // Act
    await env.fire("notificationclick", {
      notification: { close, data: { path: "/agents/lyre/chat/s/chat:7" } },
    });

    // Assert
    expect(close).toHaveBeenCalledTimes(1);
    expect(client.focus).toHaveBeenCalledTimes(1);
    expect(client.messages).toEqual([
      { type: "egopulse:navigate", path: "/agents/lyre/chat/s/chat:7" },
    ]);
    expect(env.clients.openWindow).not.toHaveBeenCalled();
  });

  it("opens_a_new_window_when_no_client_exist", async () => {
    // Arrange
    const env = loadSw();
    const close = vi.fn();

    // Act
    await env.fire("notificationclick", {
      notification: { close, data: { path: "/config" } },
    });

    // Assert
    expect(close).toHaveBeenCalledTimes(1);
    expect(env.clients.openWindow).toHaveBeenCalledWith("https://app.example/config");
  });

  it.each(["https://evil.example/phish", "//evil.example/phish", "javascript:alert(1)"])(
    "rejects_an_external_navigation_target (%s)",
    async (path) => {
      // Arrange
      const client = makeClient();
      const env = loadSw([client]);
      const close = vi.fn();

      // Act
      await env.fire("notificationclick", {
        notification: { close, data: { path } },
      });

      // Assert
      expect(close).toHaveBeenCalledTimes(1);
      expect(client.focus).not.toHaveBeenCalled();
      expect(client.messages).toEqual([]);
      expect(env.clients.openWindow).not.toHaveBeenCalled();
    },
  );
});
