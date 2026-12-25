import { afterEach, describe, expect, it, vi } from "vitest";

import {
  deleteAllPushSubscriptions,
  deletePushSubscription,
  fetchVapidPublicKey,
  registerPushSubscription,
  sendTestPushNotification,
  syncPushSubscription,
  updatePushSubscription,
} from "../push";

const SETTINGS = {
  id: "sub-1",
  notify_turn_completed: true,
  notify_turn_failed: true,
  notify_pulse: true,
  show_preview: false,
};

const PAYLOAD = {
  endpoint: "https://push.example/sub",
  keys: { p256dh: "key", auth: "auth" },
};

function stubFetch(responses: unknown[]) {
  const fetchMock = vi.fn();
  let index = 0;
  fetchMock.mockImplementation(async () => {
    const body = responses[index];
    index += 1;
    return new Response(JSON.stringify(body), { status: 200 });
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("push API", () => {
  it("uses the documented routes and methods", async () => {
    // Arrange
    const fetchMock = stubFetch([
      { public_key: "AQIDBA" },
      SETTINGS,
      SETTINGS,
      SETTINGS,
      { ok: true },
      { ok: true },
      { status: "sent" },
    ]);

    // Act
    const key = await fetchVapidPublicKey("token");
    await registerPushSubscription("token", PAYLOAD);
    await syncPushSubscription("token", "sub-1", PAYLOAD);
    await updatePushSubscription("token", "sub-1", { show_preview: true });
    await deletePushSubscription("token", "sub-1");
    await deleteAllPushSubscriptions("token");
    const status = await sendTestPushNotification("token", "sub-1");

    // Assert
    expect(key).toBe("AQIDBA");
    expect(status).toBe("sent");
    const calls = fetchMock.mock.calls.map(([path, init]) => ({
      path,
      method: (init as RequestInit).method ?? "GET",
      body: (init as RequestInit).body,
    }));
    expect(calls).toEqual([
      { path: "/api/push/vapid-public-key", method: "GET", body: undefined },
      { path: "/api/push/subscriptions", method: "POST", body: JSON.stringify(PAYLOAD) },
      {
        path: "/api/push/subscriptions/sub-1",
        method: "PUT",
        body: JSON.stringify(PAYLOAD),
      },
      {
        path: "/api/push/subscriptions/sub-1",
        method: "PATCH",
        body: JSON.stringify({ show_preview: true }),
      },
      { path: "/api/push/subscriptions/sub-1", method: "DELETE", body: undefined },
      { path: "/api/push/subscriptions", method: "DELETE", body: undefined },
      {
        path: "/api/push/subscriptions/sub-1/test",
        method: "POST",
        body: undefined,
      },
    ]);
  });

  it("returns_gone_from_a_test_notification", async () => {
    // Arrange
    stubFetch([{ status: "gone" }]);

    // Act
    const status = await sendTestPushNotification("token", "sub-1");

    // Assert
    expect(status).toBe("gone");
  });
});
