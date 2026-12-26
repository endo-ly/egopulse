// Mock Push subscription API for the development server. Mirrors the wire
// contract of /api/push: settings are the public subscription objects and
// endpoints and keys never appear in a response.

const PUBLIC_KEY =
  "BEi9aXuN0h1L_oIZtEDrpCZvL70j6dmDxuqhlu855d1Ipw8vl3F8yetf4YmtkxYFvYJrm-DlPyw4soLNdl3JpUM";

interface StoredSubscription {
  settings: {
    id: string;
    notify_turn_completed: boolean;
    notify_turn_failed: boolean;
    notify_pulse: boolean;
    show_preview: boolean;
  };
  endpoint: string;
  keys: { p256dh: string; auth: string };
}

const subscriptions = new Map<string, StoredSubscription>();
let nextId = 1;

function isHttpsUrl(value: string): boolean {
  try {
    return new URL(value).protocol === "https:";
  } catch {
    return false;
  }
}

function parsePayload(body: unknown): { endpoint: string; keys: { p256dh: string; auth: string } } | null {
  if (!body || typeof body !== "object") return null;
  const { endpoint, keys } = body as { endpoint?: unknown; keys?: unknown };
  if (typeof endpoint !== "string" || !isHttpsUrl(endpoint)) return null;
  if (!keys || typeof keys !== "object") return null;
  const { p256dh, auth } = keys as { p256dh?: unknown; auth?: unknown };
  if (typeof p256dh !== "string" || p256dh === "" || typeof auth !== "string" || auth === "") {
    return null;
  }
  return { endpoint, keys: { p256dh, auth } };
}

const BOOLEAN_FIELDS = [
  "notify_turn_completed",
  "notify_turn_failed",
  "notify_pulse",
  "show_preview",
] as const;

type SettingsPatch = Partial<Record<(typeof BOOLEAN_FIELDS)[number], boolean>>;

function parsePatch(body: unknown): SettingsPatch | null {
  if (!body || typeof body !== "object") return null;
  const patch: SettingsPatch = {};
  for (const [key, value] of Object.entries(body as Record<string, unknown>)) {
    if (!(BOOLEAN_FIELDS as readonly string[]).includes(key) || typeof value !== "boolean") {
      return null;
    }
    patch[key as (typeof BOOLEAN_FIELDS)[number]] = value;
  }
  return patch;
}

export function handlePushApi(
  method: string,
  pathname: string,
  body: unknown,
): { status: number; body: unknown } | null {
  if (pathname === "/api/push/vapid-public-key") {
    if (method !== "GET") return { status: 405, body: { ok: false, error: "method_not_allowed" } };
    return { status: 200, body: { public_key: PUBLIC_KEY } };
  }

  if (pathname === "/api/push/subscriptions") {
    if (method === "POST") {
      const payload = parsePayload(body);
      if (!payload) return { status: 400, body: { ok: false, error: "invalid_subscription" } };
      for (const entry of subscriptions.values()) {
        if (entry.endpoint === payload.endpoint) {
          entry.keys = payload.keys;
          return { status: 200, body: entry.settings };
        }
      }
      const id = `push-${nextId++}`;
      const stored: StoredSubscription = {
        settings: {
          id,
          notify_turn_completed: true,
          notify_turn_failed: true,
          notify_pulse: true,
          show_preview: false,
        },
        endpoint: payload.endpoint,
        keys: payload.keys,
      };
      subscriptions.set(id, stored);
      return { status: 200, body: stored.settings };
    }
    if (method === "DELETE") {
      subscriptions.clear();
      return { status: 200, body: { ok: true } };
    }
    return { status: 405, body: { ok: false, error: "method_not_allowed" } };
  }

  const testMatch = pathname.match(/^\/api\/push\/subscriptions\/([^/]+)\/test$/);
  if (testMatch) {
    if (method !== "POST") return { status: 405, body: { ok: false, error: "method_not_allowed" } };
    const id = decodeURIComponent(testMatch[1]);
    if (!subscriptions.has(id)) return { status: 404, body: { ok: false, error: "not_found" } };
    return { status: 200, body: { status: "sent" } };
  }

  const idMatch = pathname.match(/^\/api\/push\/subscriptions\/([^/]+)$/);
  if (idMatch) {
    const id = decodeURIComponent(idMatch[1]);
    if (method === "PUT") {
      const payload = parsePayload(body);
      if (!payload) return { status: 400, body: { ok: false, error: "invalid_subscription" } };
      const entry = subscriptions.get(id);
      if (!entry) return { status: 404, body: { ok: false, error: "not_found" } };
      entry.endpoint = payload.endpoint;
      entry.keys = payload.keys;
      return { status: 200, body: entry.settings };
    }
    if (method === "PATCH") {
      const patch = parsePatch(body);
      if (!patch) return { status: 400, body: { ok: false, error: "invalid_patch" } };
      const entry = subscriptions.get(id);
      if (!entry) return { status: 404, body: { ok: false, error: "not_found" } };
      Object.assign(entry.settings, patch);
      return { status: 200, body: entry.settings };
    }
    if (method === "DELETE") {
      subscriptions.delete(id);
      return { status: 200, body: { ok: true } };
    }
    return { status: 405, body: { ok: false, error: "method_not_allowed" } };
  }

  return null;
}
