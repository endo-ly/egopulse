import { apiFetch } from "./client";

export interface PushSubscriptionSettings {
  id: string;
  notify_turn_completed: boolean;
  notify_turn_failed: boolean;
  notify_pulse: boolean;
  show_preview: boolean;
}

export type PushSettingsPatch = Partial<
  Pick<
    PushSubscriptionSettings,
    "notify_turn_completed" | "notify_turn_failed" | "notify_pulse" | "show_preview"
  >
>;

export interface PushSubscriptionPayload {
  endpoint: string;
  keys: {
    p256dh: string;
    auth: string;
  };
}

export type PushTestStatus = "sent" | "gone";

export async function fetchVapidPublicKey(
  authToken: string,
  signal?: AbortSignal,
): Promise<string> {
  const data = await apiFetch<{ public_key: string }>("/api/push/vapid-public-key", authToken, {
    signal,
  });
  return data.public_key;
}

export async function registerPushSubscription(
  authToken: string,
  payload: PushSubscriptionPayload,
  signal?: AbortSignal,
): Promise<PushSubscriptionSettings> {
  return apiFetch<PushSubscriptionSettings>("/api/push/subscriptions", authToken, {
    method: "POST",
    body: JSON.stringify(payload),
    signal,
  });
}

export async function syncPushSubscription(
  authToken: string,
  id: string,
  payload: PushSubscriptionPayload,
  signal?: AbortSignal,
): Promise<PushSubscriptionSettings> {
  return apiFetch<PushSubscriptionSettings>(
    `/api/push/subscriptions/${encodeURIComponent(id)}`,
    authToken,
    {
      method: "PUT",
      body: JSON.stringify(payload),
      signal,
    },
  );
}

export async function updatePushSubscription(
  authToken: string,
  id: string,
  patch: PushSettingsPatch,
  signal?: AbortSignal,
): Promise<PushSubscriptionSettings> {
  return apiFetch<PushSubscriptionSettings>(
    `/api/push/subscriptions/${encodeURIComponent(id)}`,
    authToken,
    {
      method: "PATCH",
      body: JSON.stringify(patch),
      signal,
    },
  );
}

export async function deletePushSubscription(
  authToken: string,
  id: string,
  signal?: AbortSignal,
): Promise<void> {
  await apiFetch<{ ok: boolean }>(`/api/push/subscriptions/${encodeURIComponent(id)}`, authToken, {
    method: "DELETE",
    signal,
  });
}

export async function deleteAllPushSubscriptions(
  authToken: string,
  signal?: AbortSignal,
): Promise<void> {
  await apiFetch<{ ok: boolean }>("/api/push/subscriptions", authToken, {
    method: "DELETE",
    signal,
  });
}

export async function sendTestPushNotification(
  authToken: string,
  id: string,
  signal?: AbortSignal,
): Promise<PushTestStatus> {
  const data = await apiFetch<{ status: PushTestStatus }>(
    `/api/push/subscriptions/${encodeURIComponent(id)}/test`,
    authToken,
    {
      method: "POST",
      signal,
    },
  );
  return data.status;
}
