const ACTIVE_CHAT_QUERY = "egopulse:active-chat-query";
const NAVIGATE = "egopulse:navigate";
const QUERY_TIMEOUT_MS = 500;
const FALLBACK_TITLE = "EgoPulse";
const FALLBACK_BODY = "新しい通知があります";
const FALLBACK_TAG = "egopulse-generic";

function parsePayload(data) {
  if (!data) return null;
  try {
    const parsed = data.json();
    if (!parsed || typeof parsed !== "object") return null;
    const { title, body, tag, path, chat_id: chatId } = parsed;
    if (
      typeof title !== "string" ||
      typeof body !== "string" ||
      typeof tag !== "string" ||
      typeof path !== "string" ||
      tag.trim() === "" ||
      path.trim() === ""
    ) {
      return null;
    }
    if (chatId !== undefined && chatId !== null && !Number.isInteger(chatId)) return null;
    return {
      title,
      body,
      tag,
      path,
      chatId: typeof chatId === "number" ? chatId : null,
    };
  } catch {
    return null;
  }
}

function isDisplayedInVisibleClient(clients, targetChatId) {
  return new Promise((resolve) => {
    const visible = clients.filter((client) => client.visibilityState === "visible");
    if (visible.length === 0) {
      resolve(false);
      return;
    }
    const ports = [];
    let remaining = visible.length;
    let done = false;
    const finish = (matched) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      for (const port of ports) {
        try {
          port.close();
        } catch {
          // Closing an already closed port is harmless.
        }
      }
      resolve(matched);
    };
    const timer = setTimeout(() => finish(false), QUERY_TIMEOUT_MS);
    for (const client of visible) {
      const channel = new MessageChannel();
      ports.push(channel.port1);
      channel.port1.onmessage = (event) => {
        if (done) return;
        const chatId = event.data && event.data.chat_id;
        if (chatId === targetChatId) {
          finish(true);
          return;
        }
        remaining -= 1;
        if (remaining <= 0) finish(false);
      };
      try {
        client.postMessage({ type: ACTIVE_CHAT_QUERY }, [channel.port2]);
      } catch {
        remaining -= 1;
        if (remaining <= 0) finish(false);
      }
    }
  });
}

async function handlePush(event) {
  const payload = parsePayload(event.data);
  if (payload && payload.chatId !== null) {
    const clients = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    if (await isDisplayedInVisibleClient(clients, payload.chatId)) return;
  }

  const title = payload ? payload.title : FALLBACK_TITLE;
  const body = payload ? payload.body : FALLBACK_BODY;
  const tag = payload ? payload.tag : FALLBACK_TAG;
  const path = payload ? payload.path : "/";
  const chatId = payload ? payload.chatId : null;

  await self.registration.showNotification(title, {
    body,
    tag,
    renotify: true,
    data: { path, chat_id: chatId },
  });
}

async function handleNotificationClick(event) {
  event.notification.close();
  const data = event.notification.data;
  const rawPath = data && data.path;
  if (typeof rawPath !== "string" || rawPath === "") return;

  let url;
  try {
    url = new URL(rawPath, self.location.origin);
  } catch {
    return;
  }
  if (url.origin !== self.location.origin) return;

  const clients = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
  const client = clients.find((candidate) => candidate.focused) || clients[0];
  if (client) {
    await client.focus();
    client.postMessage({ type: NAVIGATE, path: url.pathname });
    return;
  }
  await self.clients.openWindow(url.href);
}

self.addEventListener("install", (event) => {
  event.waitUntil(self.skipWaiting());
});

self.addEventListener("activate", (event) => {
  event.waitUntil(self.clients.claim());
});

self.addEventListener("push", (event) => {
  event.waitUntil(handlePush(event));
});

self.addEventListener("notificationclick", (event) => {
  event.waitUntil(handleNotificationClick(event));
});
