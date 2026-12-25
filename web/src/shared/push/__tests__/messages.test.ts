import { describe, expect, it, vi } from "vitest";

import { installPushMessageHandlers } from "../messages";

function createContainer() {
  const listeners = new Set<(event: MessageEvent) => void>();
  return {
    addEventListener: vi.fn((type: string, listener: (event: MessageEvent) => void) => {
      if (type === "message") listeners.add(listener);
    }),
    removeEventListener: vi.fn((type: string, listener: (event: MessageEvent) => void) => {
      if (type === "message") listeners.delete(listener);
    }),
    dispatch: (data: unknown, ports: { postMessage: (data: unknown) => void }[] = []) => {
      for (const listener of listeners) {
        listener({ data, ports } as unknown as MessageEvent);
      }
    },
    listenerCount: () => listeners.size,
  };
}

describe("push message handlers", () => {
  it("answers_active_chat_queries_with_the_current_chat_id", () => {
    // Arrange
    const container = createContainer();
    const getActiveChatId = vi.fn(() => 12);
    const onNavigate = vi.fn();
    installPushMessageHandlers(container as unknown as ServiceWorkerContainer, {
      getActiveChatId,
      onNavigate,
    });
    const port = { postMessage: vi.fn() };

    // Act
    container.dispatch({ type: "egopulse:active-chat-query" }, [port]);

    // Assert
    expect(getActiveChatId).toHaveBeenCalledTimes(1);
    expect(port.postMessage).toHaveBeenCalledWith({ chat_id: 12 });
    expect(onNavigate).not.toHaveBeenCalled();
  });

  it("answers_null_when_no_chat_screen_is_displayed", () => {
    // Arrange
    const container = createContainer();
    installPushMessageHandlers(container as unknown as ServiceWorkerContainer, {
      getActiveChatId: () => null,
      onNavigate: vi.fn(),
    });
    const port = { postMessage: vi.fn() };

    // Act
    container.dispatch({ type: "egopulse:active-chat-query" }, [port]);

    // Assert
    expect(port.postMessage).toHaveBeenCalledWith({ chat_id: null });
  });

  it("forwards_navigation_requests_to_the_app", () => {
    // Arrange
    const container = createContainer();
    const onNavigate = vi.fn();
    installPushMessageHandlers(container as unknown as ServiceWorkerContainer, {
      getActiveChatId: () => null,
      onNavigate,
    });

    // Act
    container.dispatch({ type: "egopulse:navigate", path: "/config" });

    // Assert
    expect(onNavigate).toHaveBeenCalledWith("/config");
  });

  it("ignores_unknown_and_malformed_messages", () => {
    // Arrange
    const container = createContainer();
    const onNavigate = vi.fn();
    const getActiveChatId = vi.fn(() => null);
    installPushMessageHandlers(container as unknown as ServiceWorkerContainer, {
      getActiveChatId,
      onNavigate,
    });

    // Act
    container.dispatch(null);
    container.dispatch({ type: "other" });
    container.dispatch({ type: "egopulse:navigate", path: 5 });

    // Assert
    expect(onNavigate).not.toHaveBeenCalled();
    expect(getActiveChatId).not.toHaveBeenCalled();
  });

  it("stops_listening_when_cleaned_up", () => {
    // Arrange
    const container = createContainer();
    const onNavigate = vi.fn();
    const remove = installPushMessageHandlers(container as unknown as ServiceWorkerContainer, {
      getActiveChatId: () => null,
      onNavigate,
    });
    expect(container.listenerCount()).toBe(1);

    // Act
    remove();
    container.dispatch({ type: "egopulse:navigate", path: "/config" });

    // Assert
    expect(container.listenerCount()).toBe(0);
    expect(onNavigate).not.toHaveBeenCalled();
  });
});
