import { describe, expect, it, vi } from "vitest";

import { installPushMessageHandlers } from "../messages";
import { createFakeServiceWorkerContainer } from "./fakeServiceWorkerContainer";

describe("push message handlers", () => {
  it("answers_active_chat_queries_with_the_current_chat_id", () => {
    // Arrange
    const worker = createFakeServiceWorkerContainer();
    const getActiveChatId = vi.fn(() => 12);
    const onNavigate = vi.fn();
    installPushMessageHandlers(worker.container, {
      getActiveChatId,
      onNavigate,
    });
    const port = { postMessage: vi.fn() };

    // Act
    worker.dispatch({ type: "egopulse:active-chat-query" }, [port]);

    // Assert
    expect(getActiveChatId).toHaveBeenCalledTimes(1);
    expect(port.postMessage).toHaveBeenCalledWith({ chat_id: 12 });
    expect(onNavigate).not.toHaveBeenCalled();
  });

  it("answers_null_when_no_chat_screen_is_displayed", () => {
    // Arrange
    const worker = createFakeServiceWorkerContainer();
    installPushMessageHandlers(worker.container, {
      getActiveChatId: () => null,
      onNavigate: vi.fn(),
    });
    const port = { postMessage: vi.fn() };

    // Act
    worker.dispatch({ type: "egopulse:active-chat-query" }, [port]);

    // Assert
    expect(port.postMessage).toHaveBeenCalledWith({ chat_id: null });
  });

  it("forwards_navigation_requests_to_the_app", () => {
    // Arrange
    const worker = createFakeServiceWorkerContainer();
    const onNavigate = vi.fn();
    installPushMessageHandlers(worker.container, {
      getActiveChatId: () => null,
      onNavigate,
    });

    // Act
    worker.dispatch({ type: "egopulse:navigate", path: "/config" });

    // Assert
    expect(onNavigate).toHaveBeenCalledWith("/config");
  });

  it("ignores_unknown_and_malformed_messages", () => {
    // Arrange
    const worker = createFakeServiceWorkerContainer();
    const onNavigate = vi.fn();
    const getActiveChatId = vi.fn(() => null);
    installPushMessageHandlers(worker.container, {
      getActiveChatId,
      onNavigate,
    });

    // Act
    worker.dispatch(null);
    worker.dispatch({ type: "other" });
    worker.dispatch({ type: "egopulse:navigate", path: 5 });

    // Assert
    expect(onNavigate).not.toHaveBeenCalled();
    expect(getActiveChatId).not.toHaveBeenCalled();
  });

  it("stops_listening_when_cleaned_up", () => {
    // Arrange
    const worker = createFakeServiceWorkerContainer();
    const onNavigate = vi.fn();
    const remove = installPushMessageHandlers(worker.container, {
      getActiveChatId: () => null,
      onNavigate,
    });
    expect(worker.listenerCount()).toBe(1);

    // Act
    remove();
    worker.dispatch({ type: "egopulse:navigate", path: "/config" });

    // Assert
    expect(worker.listenerCount()).toBe(0);
    expect(onNavigate).not.toHaveBeenCalled();
  });
});
