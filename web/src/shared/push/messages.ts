export interface PushMessageHandlers {
  getActiveChatId: () => number | null;
  onNavigate: (path: string) => void;
}

export function installPushMessageHandlers(
  container: ServiceWorkerContainer | null | undefined,
  handlers: PushMessageHandlers,
): () => void {
  if (!container || typeof container.addEventListener !== "function") {
    return () => {};
  }

  const onMessage = (event: MessageEvent) => {
    const data = event.data as { type?: unknown; path?: unknown } | null;
    if (!data || typeof data !== "object") return;
    if (data.type === "egopulse:active-chat-query") {
      const port = event.ports?.[0];
      if (port) port.postMessage({ chat_id: handlers.getActiveChatId() });
      return;
    }
    if (data.type === "egopulse:navigate" && typeof data.path === "string") {
      handlers.onNavigate(data.path);
    }
  };

  container.addEventListener("message", onMessage as EventListener);
  return () => {
    container.removeEventListener("message", onMessage as EventListener);
  };
}
