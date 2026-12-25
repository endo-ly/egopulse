import type { PushPlatform, PushSubscriptionHandle } from "./controller";

const PUSH_SUBSCRIPTION_ID_STORAGE_KEY = "egopulse.pushSubscriptionId.v1";

function serviceWorkerContainer(): ServiceWorkerContainer | null {
  const navigator = globalThis.navigator as
    | (Navigator & { serviceWorker?: ServiceWorkerContainer })
    | undefined;
  return navigator?.serviceWorker ?? null;
}

function notificationApi(): typeof Notification | null {
  const value = (globalThis as { Notification?: typeof Notification }).Notification;
  return value ?? null;
}

function pushManagerApi(): unknown {
  return (globalThis as { PushManager?: unknown }).PushManager;
}

function toHandle(subscription: PushSubscription): PushSubscriptionHandle {
  const json = subscription.toJSON();
  const keys = json.keys;
  if (typeof json.endpoint !== "string" || !keys?.p256dh || !keys.auth) {
    throw new Error("Push subscription is missing its endpoint or keys");
  }
  const serverKey = subscription.options?.applicationServerKey;
  return {
    endpoint: json.endpoint,
    keys: { p256dh: keys.p256dh, auth: keys.auth },
    applicationServerKey: serverKey ? new Uint8Array(serverKey.slice(0)) : null,
    unsubscribe: async () => {
      await subscription.unsubscribe();
    },
  };
}

export function createBrowserPlatform(): PushPlatform {
  return {
    isSecureContext: () => globalThis.isSecureContext === true,
    hasServiceWorker: () => serviceWorkerContainer() !== null,
    hasPushManager: () => pushManagerApi() !== undefined,
    hasNotification: () => notificationApi() !== null,
    getPermission: () => notificationApi()?.permission ?? "default",
    requestPermission: async () => {
      const notification = notificationApi();
      if (!notification) return "default";
      return notification.requestPermission();
    },
    registerServiceWorker: async () => {
      const container = serviceWorkerContainer();
      if (!container) throw new Error("Service Worker is unavailable");
      await container.register("/sw.js");
    },
    getSubscription: async () => {
      const container = serviceWorkerContainer();
      if (!container) throw new Error("Service Worker is unavailable");
      const registration = await container.getRegistration();
      if (!registration) return null;
      const subscription = await registration.pushManager.getSubscription();
      return subscription ? toHandle(subscription) : null;
    },
    subscribe: async (applicationServerKey: Uint8Array) => {
      const container = serviceWorkerContainer();
      if (!container) throw new Error("Service Worker is unavailable");
      const existing = await container.getRegistration();
      if (!existing) await container.register("/sw.js");
      const registration = await container.ready;
      const subscription = await registration.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey: applicationServerKey.slice(),
      });
      return toHandle(subscription);
    },
    loadSubscriptionId: () => {
      try {
        return globalThis.localStorage?.getItem(PUSH_SUBSCRIPTION_ID_STORAGE_KEY) ?? null;
      } catch {
        return null;
      }
    },
    saveSubscriptionId: (id) => {
      try {
        if (id === null) globalThis.localStorage?.removeItem(PUSH_SUBSCRIPTION_ID_STORAGE_KEY);
        else globalThis.localStorage?.setItem(PUSH_SUBSCRIPTION_ID_STORAGE_KEY, id);
      } catch {
        // Storage can be unavailable (e.g. private browsing); the subscription
        // is then treated as untracked on the next start.
      }
    },
  };
}
