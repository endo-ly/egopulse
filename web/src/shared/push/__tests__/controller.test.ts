import { afterEach, describe, expect, it, vi, type Mock } from "vitest";

import { ApiError } from "../../api/errors";
import type {
  PushSettingsPatch,
  PushSubscriptionPayload,
  PushSubscriptionSettings,
  PushTestStatus,
} from "../../api/push";
import {
  PushController,
  type PushApi,
  type PushPlatform,
  type PushSubscriptionHandle,
} from "../controller";

const KEY_BYTES = new Uint8Array([1, 2, 3, 4]);
const KEY = "AQIDBA";
const DEFAULT_KEYS = { p256dh: "p256dh-key", auth: "auth-key" };
const TOKEN = "auth-token";

function settingsWith(
  id: string,
  overrides: Partial<PushSubscriptionSettings> = {},
): PushSubscriptionSettings {
  return {
    id,
    notify_turn_completed: true,
    notify_turn_failed: true,
    notify_pulse: true,
    show_preview: false,
    ...overrides,
  };
}

function abortError(): Error {
  const error = new Error("aborted");
  error.name = "AbortError";
  return error;
}

interface FakeSubscription extends PushSubscriptionHandle {
  unsubscribed: boolean;
  unsubscribe: Mock<() => Promise<void>>;
}

interface HarnessInit {
  secure?: boolean;
  serviceWorker?: boolean;
  pushManager?: boolean;
  notification?: boolean;
  permission?: NotificationPermission;
  requestPermissionResult?: NotificationPermission;
  subscription?: {
    endpoint?: string;
    key?: Uint8Array | null;
    keys?: { p256dh: string; auth: string };
  } | null;
  savedId?: string | null;
  publicKey?: string;
  syncSettings?: PushSubscriptionSettings;
  registeredSettings?: PushSubscriptionSettings;
}

function createHarness(init: HarnessInit = {}) {
  const secure = init.secure ?? true;
  const serviceWorker = init.serviceWorker ?? true;
  const pushManager = init.pushManager ?? true;
  const notification = init.notification ?? true;
  let permission: NotificationPermission = init.permission ?? "granted";
  let savedId: string | null = init.savedId ?? null;
  let storageReadable = true;
  const events: string[] = [];
  let subscription: FakeSubscription | null = null;
  let subscribeCount = 0;

  const makeSubscription = (
    endpoint: string,
    key: Uint8Array | null,
    keys = DEFAULT_KEYS,
  ): FakeSubscription => {
    const sub: FakeSubscription = {
      endpoint,
      keys,
      applicationServerKey: key,
      unsubscribed: false,
      unsubscribe: vi.fn(async () => {
        events.push(`unsubscribe:${endpoint}`);
        sub.unsubscribed = true;
        if (subscription === sub) subscription = null;
      }),
    };
    return sub;
  };

  if (init.subscription) {
    subscription = makeSubscription(
      init.subscription.endpoint ?? "https://push.example/old",
      init.subscription.key === undefined ? KEY_BYTES : init.subscription.key,
      init.subscription.keys ?? DEFAULT_KEYS,
    );
  }

  const registerServiceWorker = vi.fn(async () => {
    events.push("register");
  });
  const requestPermission = vi.fn(async () => {
    events.push("permission");
    permission = init.requestPermissionResult ?? "granted";
    return permission;
  });
  const getSubscription = vi.fn(async () => subscription);
  const subscribe = vi.fn(async (key: Uint8Array) => {
    events.push("subscribe");
    subscribeCount += 1;
    const created = makeSubscription(`https://push.example/new-${subscribeCount}`, key);
    subscription = created;
    return created;
  });
  const saveSubscriptionId = vi.fn((id: string | null) => {
    events.push(`saveId:${id ?? "null"}`);
    savedId = id;
  });

  const platform: PushPlatform = {
    isSecureContext: () => secure,
    hasServiceWorker: () => serviceWorker,
    hasPushManager: () => pushManager,
    hasNotification: () => notification,
    getPermission: () => permission,
    requestPermission,
    registerServiceWorker,
    getSubscription,
    subscribe,
    loadSubscriptionId: () => (storageReadable ? savedId : null),
    saveSubscriptionId,
  };

  const fetchVapidPublicKey = vi.fn(
    async (_token: string, _signal?: AbortSignal) => {
      events.push("key");
      return init.publicKey ?? KEY;
    },
  );
  const registerPushSubscription = vi.fn(
    async (
      _token: string,
      _payload: PushSubscriptionPayload,
      _signal?: AbortSignal,
    ) => {
      events.push("post");
      return init.registeredSettings ?? settingsWith("sub-new");
    },
  );
  const syncPushSubscription = vi.fn(
    async (
      _token: string,
      _id: string,
      _payload: PushSubscriptionPayload,
      _signal?: AbortSignal,
    ) => {
      events.push("put");
      return init.syncSettings ?? settingsWith("sub-1");
    },
  );
  const updatePushSubscription = vi.fn(
    async (
      _token: string,
      _id: string,
      _patch: PushSettingsPatch,
      _signal?: AbortSignal,
    ) => {
      events.push("patch");
      return init.syncSettings ?? settingsWith("sub-1");
    },
  );
  const deletePushSubscription = vi.fn(
    async (_token: string, _id: string, _signal?: AbortSignal) => {
      events.push("delete");
    },
  );
  const deleteAllPushSubscriptions = vi.fn(
    async (_token: string, _signal?: AbortSignal) => {
      events.push("delete-all");
    },
  );
  const sendTestPushNotification = vi.fn(
    async (
      _token: string,
      _id: string,
      _signal?: AbortSignal,
    ): Promise<PushTestStatus> => {
      events.push("test");
      return "sent";
    },
  );

  const api: PushApi = {
    fetchVapidPublicKey,
    registerPushSubscription,
    syncPushSubscription,
    updatePushSubscription,
    deletePushSubscription,
    deleteAllPushSubscriptions,
    sendTestPushNotification,
  };

  const controller = new PushController(platform, api);

  return {
    controller,
    events,
    subscription: () => subscription,
    savedId: () => savedId,
    setStorageReadable: (readable: boolean) => {
      storageReadable = readable;
    },
    setPermission: (next: NotificationPermission) => {
      permission = next;
    },
    spies: {
      registerServiceWorker,
      requestPermission,
      getSubscription,
      subscribe,
      saveSubscriptionId,
      fetchVapidPublicKey,
      registerPushSubscription,
      syncPushSubscription,
      updatePushSubscription,
      deletePushSubscription,
      deleteAllPushSubscriptions,
      sendTestPushNotification,
    },
  };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("PushController startup", () => {
  it.each([
    [{ secure: false }, "insecure-context"],
    [{ serviceWorker: false }, "service-worker-unavailable"],
    [{ pushManager: false }, "push-manager-unavailable"],
    [{ notification: false }, "notifications-unavailable"],
  ] as const)("reports_the_unavailable_reason", async (init, reason) => {
    // Arrange
    const harness = createHarness(init);

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "unsupported",
      reason,
      busy: null,
    });
    expect(harness.spies.registerServiceWorker).not.toHaveBeenCalled();
    expect(harness.spies.getSubscription).not.toHaveBeenCalled();
  });

  it("reports_denied_permission_without_registering_a_worker", async () => {
    // Arrange
    const harness = createHarness({ permission: "denied" });

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.controller.getState()).toEqual({ kind: "denied", busy: null });
    expect(harness.spies.registerServiceWorker).not.toHaveBeenCalled();
    expect(harness.spies.requestPermission).not.toHaveBeenCalled();
  });

  it("becomes_not_subscribed_when_the_device_has_no_local_subscription", async () => {
    // Arrange
    const harness = createHarness();

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.spies.registerServiceWorker).toHaveBeenCalledTimes(1);
    expect(harness.spies.syncPushSubscription).not.toHaveBeenCalled();
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
  });

  it("deletes_a_saved_server_record_when_the_local_subscription_is_gone", async () => {
    // Arrange
    const harness = createHarness({ savedId: "sub-old" });

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.spies.deletePushSubscription).toHaveBeenCalledWith(
      TOKEN,
      "sub-old",
      expect.any(AbortSignal),
    );
    expect(harness.savedId()).toBeNull();
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
  });

  it("stays_not_subscribed_and_warns_when_the_best_effort_delete_fails", async () => {
    // Arrange
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const harness = createHarness({ savedId: "sub-old" });
    harness.spies.deletePushSubscription.mockRejectedValueOnce(
      new ApiError(502, "bad gateway"),
    );

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.savedId()).toBeNull();
    expect(warn).toHaveBeenCalledTimes(1);
  });

  it("unsubscribes_a_local_subscription_that_has_no_saved_id", async () => {
    // Arrange
    const harness = createHarness({ subscription: {}, savedId: null });

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.subscription()).toBeNull();
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
    expect(harness.spies.syncPushSubscription).not.toHaveBeenCalled();
  });

  it("syncs_a_matching_subscription_with_put_and_restores_settings", async () => {
    // Arrange
    const settings = settingsWith("sub-1", { show_preview: true, notify_pulse: false });
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
      syncSettings: settings,
    });

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings,
      busy: null,
    });
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
    expect(harness.spies.syncPushSubscription).toHaveBeenCalledWith(
      TOKEN,
      "sub-1",
      { endpoint: "https://push.example/current", keys: DEFAULT_KEYS },
      expect.any(AbortSignal),
    );
  });

  it("clears_the_local_subscription_when_sync_returns_not_found", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    harness.spies.syncPushSubscription.mockRejectedValueOnce(
      new ApiError(404, "not found"),
    );

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.subscription()).toBeNull();
    expect(harness.savedId()).toBeNull();
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
  });

  it("does_not_resurrect_a_subscription_after_all_devices_were_cleared", async () => {
    // Arrange: another device still has its local subscription and old id,
    // but the server no longer has any record for it.
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/other-device" },
      savedId: "sub-other",
    });
    harness.spies.syncPushSubscription.mockRejectedValueOnce(
      new ApiError(404, "not found"),
    );

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
    expect(harness.subscription()).toBeNull();
    expect(harness.savedId()).toBeNull();
  });

  it("recreates_a_subscription_when_the_public_key_changed", async () => {
    // Arrange
    const newKey = new Uint8Array([5, 6, 7, 8]);
    const oldKey = new Uint8Array([9, 9, 9]);
    const subscribed = settingsWith("sub-new");
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/old", key: oldKey },
      savedId: "sub-old",
      publicKey: "BQYHCA",
      registeredSettings: subscribed,
    });

    // Act
    await harness.controller.setAuthToken(TOKEN);

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: subscribed,
      busy: null,
    });
    expect(harness.spies.subscribe).toHaveBeenCalledTimes(1);
    expect(harness.spies.subscribe).toHaveBeenCalledWith(newKey);
    expect(harness.spies.syncPushSubscription).not.toHaveBeenCalled();
    expect(harness.spies.registerPushSubscription).toHaveBeenCalledWith(
      TOKEN,
      { endpoint: "https://push.example/new-1", keys: DEFAULT_KEYS },
      expect.any(AbortSignal),
    );
    expect(harness.savedId()).toBe("sub-new");
  });

  it("retries_recreate_with_the_created_subscription_after_post_failure", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/old", key: new Uint8Array([9]) },
      savedId: "sub-old",
      registeredSettings: settingsWith("sub-new"),
    });
    harness.spies.registerPushSubscription.mockRejectedValueOnce(
      new ApiError(502, "bad gateway"),
    );
    await harness.controller.setAuthToken(TOKEN);
    expect(harness.controller.getState()).toMatchObject({
      kind: "sync-failed",
      operation: { kind: "recreate" },
      localSubscribed: true,
      busy: null,
    });
    expect(harness.savedId()).toBeNull();
    expect(harness.spies.subscribe).toHaveBeenCalledTimes(1);

    // Act
    await harness.controller.retry();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-new"),
      busy: null,
    });
    expect(harness.spies.subscribe).toHaveBeenCalledTimes(1);
    expect(harness.spies.registerPushSubscription).toHaveBeenCalledTimes(2);
    expect(harness.savedId()).toBe("sub-new");
  });

  it("retries_the_startup_put_without_posting_a_new_subscription", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    harness.spies.syncPushSubscription.mockRejectedValueOnce(
      new ApiError(500, "server error"),
    );
    await harness.controller.setAuthToken(TOKEN);
    expect(harness.controller.getState()).toMatchObject({
      kind: "sync-failed",
      operation: { kind: "sync" },
      localSubscribed: true,
      busy: null,
    });

    // Act
    await harness.controller.retry();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-1"),
      busy: null,
    });
    expect(harness.spies.syncPushSubscription).toHaveBeenCalledTimes(2);
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
  });

  it("lets_the_user_disable_locally_while_sync_is_failing", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    harness.spies.syncPushSubscription.mockRejectedValueOnce(
      new ApiError(500, "server error"),
    );
    await harness.controller.setAuthToken(TOKEN);
    expect(harness.controller.getState().kind).toBe("sync-failed");

    // Act
    await harness.controller.disable();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.subscription()).toBeNull();
    expect(harness.savedId()).toBeNull();
    expect(harness.spies.deletePushSubscription).toHaveBeenCalledWith(
      TOKEN,
      "sub-1",
      expect.any(AbortSignal),
    );
  });
});

describe("PushController enable", () => {
  it("requests_permission_then_creates_and_registers_a_subscription", async () => {
    // Arrange
    const harness = createHarness({
      permission: "default",
      requestPermissionResult: "granted",
    });
    await harness.controller.setAuthToken(TOKEN);
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    harness.events.splice(0);

    // Act
    await harness.controller.enable();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-new"),
      busy: null,
    });
    expect(harness.events).toEqual([
      "permission",
      "key",
      "subscribe",
      "post",
      "saveId:sub-new",
    ]);
    expect(harness.spies.subscribe).toHaveBeenCalledWith(KEY_BYTES);
    expect(harness.spies.registerPushSubscription).toHaveBeenCalledWith(
      TOKEN,
      { endpoint: "https://push.example/new-1", keys: DEFAULT_KEYS },
      expect.any(AbortSignal),
    );
  });

  it("moves_to_denied_when_permission_is_refused", async () => {
    // Arrange
    const harness = createHarness({
      permission: "default",
      requestPermissionResult: "denied",
    });
    await harness.controller.setAuthToken(TOKEN);

    // Act
    await harness.controller.enable();

    // Assert
    expect(harness.controller.getState()).toEqual({ kind: "denied", busy: null });
    expect(harness.spies.fetchVapidPublicKey).not.toHaveBeenCalled();
    expect(harness.spies.subscribe).not.toHaveBeenCalled();
  });

  it("stays_not_subscribed_when_the_permission_prompt_is_dismissed", async () => {
    // Arrange
    const harness = createHarness({
      permission: "default",
      requestPermissionResult: "default",
    });
    await harness.controller.setAuthToken(TOKEN);

    // Act
    await harness.controller.enable();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.spies.fetchVapidPublicKey).not.toHaveBeenCalled();
  });

  it("keeps_the_created_subscription_and_retries_only_the_failed_registration", async () => {
    // Arrange
    const harness = createHarness();
    await harness.controller.setAuthToken(TOKEN);
    harness.spies.registerPushSubscription.mockRejectedValueOnce(
      new ApiError(502, "bad gateway"),
    );
    await harness.controller.enable();
    expect(harness.controller.getState()).toMatchObject({
      kind: "sync-failed",
      operation: { kind: "enable" },
      localSubscribed: true,
      busy: null,
    });
    expect(harness.subscription()).not.toBeNull();

    // Act
    await harness.controller.retry();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-new"),
      busy: null,
    });
    expect(harness.spies.subscribe).toHaveBeenCalledTimes(1);
    expect(harness.spies.registerPushSubscription).toHaveBeenCalledTimes(2);
    expect(harness.savedId()).toBe("sub-new");
  });

  it("ignores_repeated_enable_calls_while_the_first_is_running", async () => {
    // Arrange
    const harness = createHarness();
    await harness.controller.setAuthToken(TOKEN);
    let releaseKey: () => void = () => {};
    const keyGate = new Promise<void>((resolve) => {
      releaseKey = resolve;
    });
    harness.spies.fetchVapidPublicKey.mockImplementationOnce(async () => {
      await keyGate;
      return KEY;
    });

    // Act
    const first = harness.controller.enable();
    const second = harness.controller.enable();
    expect(harness.controller.getState()).toMatchObject({
      kind: "not-subscribed",
      busy: "enabling",
    });
    releaseKey();
    await Promise.all([first, second]);

    // Assert
    expect(harness.controller.getState().kind).toBe("enabled");
    expect(harness.spies.subscribe).toHaveBeenCalledTimes(1);
    expect(harness.spies.registerPushSubscription).toHaveBeenCalledTimes(1);
  });

  it("turns_a_subscribe_abort_error_into_a_retryable_failure", async () => {
    // Arrange: Push service rejects subscribe with an AbortError.
    const harness = createHarness();
    await harness.controller.setAuthToken(TOKEN);
    const abortError = new Error("Registration failed - push service error");
    abortError.name = "AbortError";
    harness.spies.subscribe.mockRejectedValueOnce(abortError);

    // Act
    await harness.controller.enable();

    // Assert
    expect(harness.controller.getState()).toMatchObject({
      kind: "sync-failed",
      operation: { kind: "enable" },
      message: "Registration failed - push service error",
      localSubscribed: false,
      busy: null,
    });

    // Act: retry the enable operation.
    await harness.controller.retry();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-new"),
      busy: null,
    });
    expect(harness.spies.subscribe).toHaveBeenCalledTimes(2);
  });

  it("saves_the_registered_id_before_an_aborted_post_can_drop_it", async () => {
    // Arrange: an enable POST is in flight while the auth token changes.
    const harness = createHarness({ permission: "granted" });
    harness.spies.syncPushSubscription.mockResolvedValue(settingsWith("sub-new"));
    await harness.controller.setAuthToken(TOKEN);
    let registerStarted: () => void = () => {};
    const registerStartedPromise = new Promise<void>((resolve) => {
      registerStarted = resolve;
    });
    let releaseRegister: () => void = () => {};
    const registerGate = new Promise<void>((resolve) => {
      releaseRegister = resolve;
    });
    harness.spies.registerPushSubscription.mockImplementationOnce(async () => {
      registerStarted();
      await registerGate;
      return settingsWith("sub-new");
    });

    // Act
    const enabling = harness.controller.enable();
    await registerStartedPromise;
    const changing = harness.controller.setAuthToken("new-token");
    releaseRegister();
    await Promise.all([enabling, changing]);

    // Assert: the new startup sync uses the saved id instead of unsubscribing.
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-new"),
      busy: null,
    });
    expect(harness.savedId()).toBe("sub-new");
    expect(harness.events.some((event) => event.startsWith("unsubscribe"))).toBe(false);
    expect(harness.spies.syncPushSubscription).toHaveBeenLastCalledWith(
      "new-token",
      "sub-new",
      expect.any(Object),
      expect.any(AbortSignal),
    );
  });

  it("ignores_actions_while_startup_sync_is_checking", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    let releaseSync: () => void = () => {};
    const syncGate = new Promise<void>((resolve) => {
      releaseSync = resolve;
    });
    let syncStarted: () => void = () => {};
    const started = new Promise<void>((resolve) => {
      syncStarted = resolve;
    });
    harness.spies.syncPushSubscription.mockImplementationOnce(async () => {
      syncStarted();
      await syncGate;
      throw new ApiError(500, "server error");
    });

    // Act
    const startup = harness.controller.setAuthToken(TOKEN);
    await started;
    expect(harness.controller.getState()).toEqual({ kind: "checking" });
    const action = harness.controller.enable();
    releaseSync();
    await Promise.all([startup, action]);

    // Assert
    expect(harness.controller.getState().kind).toBe("sync-failed");
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
  });
});

describe("PushController settings and test notifications", () => {
  async function enabledHarness() {
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
      syncSettings: settingsWith("sub-1"),
    });
    await harness.controller.setAuthToken(TOKEN);
    harness.events.splice(0);
    return harness;
  }

  it("keeps_settings_visible_while_saving_a_change", async () => {
    // Arrange
    const harness = await enabledHarness();
    const oldSettings = settingsWith("sub-1");
    const updated = settingsWith("sub-1", { show_preview: true });
    let release: () => void = () => {};
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    harness.spies.updatePushSubscription.mockImplementationOnce(async () => {
      await gate;
      return updated;
    });

    // Act
    const pending = harness.controller.updateSettings({ show_preview: true });

    // Assert: the current settings stay rendered and marked busy.
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: oldSettings,
      busy: "updating-settings",
    });
    release();
    await pending;
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: updated,
      busy: null,
    });
  });

  it("sends_only_the_changed_setting_and_uses_the_returned_settings", async () => {
    // Arrange
    const harness = await enabledHarness();
    const updated = settingsWith("sub-1", { show_preview: true });
    harness.spies.updatePushSubscription.mockResolvedValueOnce(updated);

    // Act
    await harness.controller.updateSettings({ show_preview: true });

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: updated,
      busy: null,
    });
    expect(harness.spies.updatePushSubscription).toHaveBeenCalledWith(
      TOKEN,
      "sub-1",
      { show_preview: true },
      expect.any(AbortSignal),
    );
  });

  it("uses_the_enabled_subscription_id_when_storage_cannot_be_read", async () => {
    // Arrange
    const harness = await enabledHarness();
    harness.setStorageReadable(false);
    const updated = settingsWith("sub-1", { notify_pulse: false });
    harness.spies.updatePushSubscription.mockResolvedValueOnce(updated);

    // Act: update a setting and send a test notification.
    await harness.controller.updateSettings({ notify_pulse: false });
    await harness.controller.sendTest();

    // Assert: both calls use the id already held by the enabled settings.
    expect(harness.spies.updatePushSubscription).toHaveBeenCalledWith(
      TOKEN,
      "sub-1",
      { notify_pulse: false },
      expect.any(AbortSignal),
    );
    expect(harness.spies.sendTestPushNotification).toHaveBeenCalledWith(
      TOKEN,
      "sub-1",
      expect.any(AbortSignal),
    );
    expect(harness.subscription()).not.toBeNull();
    expect(harness.spies.deletePushSubscription).not.toHaveBeenCalled();
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: updated,
      busy: null,
    });
  });

  it("clears_the_local_subscription_when_setting_update_returns_not_found", async () => {
    // Arrange
    const harness = await enabledHarness();
    harness.spies.updatePushSubscription.mockRejectedValueOnce(
      new ApiError(404, "not found"),
    );

    // Act
    await harness.controller.updateSettings({ notify_pulse: false });

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.subscription()).toBeNull();
    expect(harness.savedId()).toBeNull();
  });

  it("retries_the_same_setting_patch_and_keeps_settings_in_the_failure", async () => {
    // Arrange
    const harness = await enabledHarness();
    const oldSettings = settingsWith("sub-1");
    harness.spies.updatePushSubscription.mockRejectedValueOnce(
      new ApiError(500, "server error"),
    );
    await harness.controller.updateSettings({ notify_pulse: false });
    expect(harness.controller.getState()).toMatchObject({
      kind: "sync-failed",
      operation: {
        kind: "update-settings",
        patch: { notify_pulse: false },
        settings: oldSettings,
      },
      localSubscribed: true,
      busy: null,
    });

    // Act
    await harness.controller.retry();

    // Assert
    expect(harness.controller.getState().kind).toBe("enabled");
    expect(harness.spies.updatePushSubscription).toHaveBeenNthCalledWith(
      2,
      TOKEN,
      "sub-1",
      { notify_pulse: false },
      expect.any(AbortSignal),
    );
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
  });

  it("keeps_the_enabled_state_after_a_successful_test_notification", async () => {
    // Arrange
    const harness = await enabledHarness();

    // Act
    await harness.controller.sendTest();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-1"),
      busy: null,
    });
    expect(harness.spies.sendTestPushNotification).toHaveBeenCalledWith(
      TOKEN,
      "sub-1",
      expect.any(AbortSignal),
    );
  });

  it("keeps_settings_visible_while_sending_a_test_notification", async () => {
    // Arrange
    const harness = await enabledHarness();
    let release: () => void = () => {};
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    harness.spies.sendTestPushNotification.mockImplementationOnce(async () => {
      await gate;
      return "sent";
    });

    // Act
    const pending = harness.controller.sendTest();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-1"),
      busy: "sending-test",
    });
    release();
    await pending;
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-1"),
      busy: null,
    });
  });

  it("clears_the_local_subscription_when_a_test_notification_reports_gone", async () => {
    // Arrange
    const harness = await enabledHarness();
    harness.spies.sendTestPushNotification.mockResolvedValueOnce("gone");

    // Act
    await harness.controller.sendTest();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.subscription()).toBeNull();
    expect(harness.savedId()).toBeNull();
  });

  it("retries_the_test_notification_and_keeps_settings_in_the_failure", async () => {
    // Arrange
    const harness = await enabledHarness();
    harness.spies.sendTestPushNotification.mockRejectedValueOnce(
      new ApiError(502, "bad gateway"),
    );
    await harness.controller.sendTest();
    expect(harness.controller.getState()).toMatchObject({
      kind: "sync-failed",
      operation: { kind: "test", settings: settingsWith("sub-1") },
      localSubscribed: true,
      busy: null,
    });

    // Act
    await harness.controller.retry();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-1"),
      busy: null,
    });
    expect(harness.spies.sendTestPushNotification).toHaveBeenCalledTimes(2);
  });
});

describe("PushController disable and all devices", () => {
  it("unsubscribes_locally_before_deleting_the_server_record", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    await harness.controller.setAuthToken(TOKEN);
    harness.events.splice(0);

    // Act
    await harness.controller.disable();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.events).toEqual([
      "unsubscribe:https://push.example/current",
      "saveId:null",
      "delete",
    ]);
    expect(harness.spies.deletePushSubscription).toHaveBeenCalledWith(
      TOKEN,
      "sub-1",
      expect.any(AbortSignal),
    );
  });

  it("turns_off_and_can_enable_again_when_the_server_delete_fails", async () => {
    // Arrange
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    await harness.controller.setAuthToken(TOKEN);
    harness.spies.deletePushSubscription.mockRejectedValueOnce(
      new ApiError(500, "server error"),
    );

    // Act
    await harness.controller.disable();

    // Assert: off locally and on the server best-effort failure is only a warning.
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.subscription()).toBeNull();
    expect(harness.savedId()).toBeNull();
    expect(warn).toHaveBeenCalledTimes(1);

    // Act: enable again.
    await harness.controller.enable();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-new"),
      busy: null,
    });
    expect(harness.spies.registerPushSubscription).toHaveBeenCalledTimes(1);
  });

  it("enters_sync_failed_when_the_local_unsubscribe_fails_and_retries_it", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    await harness.controller.setAuthToken(TOKEN);
    harness.subscription()?.unsubscribe.mockRejectedValueOnce(
      new Error("unsubscribe failed"),
    );

    // Act
    await harness.controller.disable();

    // Assert
    expect(harness.controller.getState()).toMatchObject({
      kind: "sync-failed",
      operation: { kind: "disable" },
      localSubscribed: true,
      busy: null,
    });
    expect(harness.subscription()).not.toBeNull();

    // Act
    await harness.controller.retry();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.subscription()).toBeNull();
    expect(harness.savedId()).toBeNull();
  });

  it("clears_every_subscription_and_the_local_one", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    await harness.controller.setAuthToken(TOKEN);
    harness.events.splice(0);

    // Act
    await harness.controller.clearAllDevices();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.subscription()).toBeNull();
    expect(harness.savedId()).toBeNull();
    expect(harness.spies.deleteAllPushSubscriptions).toHaveBeenCalledWith(
      TOKEN,
      expect.any(AbortSignal),
    );
    expect(harness.events).toEqual([
      "unsubscribe:https://push.example/current",
      "saveId:null",
      "delete-all",
    ]);
  });

  it("completes_clear_all_when_the_device_has_no_local_subscription", async () => {
    // Arrange: a device without any local subscription (e.g. no SW yet).
    const harness = createHarness();
    await harness.controller.setAuthToken(TOKEN);

    // Act
    await harness.controller.clearAllDevices();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.spies.deleteAllPushSubscriptions).toHaveBeenCalledTimes(1);
  });

  it("completes_clear_all_from_a_denied_device_without_a_local_subscription", async () => {
    // Arrange: the browser denied permission before any SW registration existed.
    const harness = createHarness({ permission: "denied" });
    await harness.controller.setAuthToken(TOKEN);
    expect(harness.controller.getState()).toEqual({ kind: "denied", busy: null });

    // Act
    await harness.controller.clearAllDevices();

    // Assert
    expect(harness.spies.deleteAllPushSubscriptions).toHaveBeenCalledTimes(1);
    expect(harness.controller.getState()).toEqual({ kind: "denied", busy: null });
  });

  it("completes_clear_all_after_service_worker_registration_failed", async () => {
    // Arrange
    const harness = createHarness();
    harness.spies.registerServiceWorker.mockRejectedValueOnce(new Error("register failed"));
    await harness.controller.setAuthToken(TOKEN);
    expect(harness.controller.getState()).toMatchObject({
      kind: "sync-failed",
      operation: { kind: "sync" },
      localSubscribed: false,
    });

    // Act
    await harness.controller.clearAllDevices();

    // Assert: the queue is not stuck and clear-all finishes.
    expect(harness.spies.deleteAllPushSubscriptions).toHaveBeenCalledTimes(1);
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
  });

  it("clear_all_works_from_an_unsupported_device_and_keeps_it_unsupported", async () => {
    // Arrange
    const harness = createHarness({ serviceWorker: false });
    await harness.controller.setAuthToken(TOKEN);
    expect(harness.controller.getState()).toEqual({
      kind: "unsupported",
      reason: "service-worker-unavailable",
      busy: null,
    });

    // Act
    await harness.controller.clearAllDevices();

    // Assert
    expect(harness.spies.deleteAllPushSubscriptions).toHaveBeenCalledTimes(1);
    expect(harness.spies.getSubscription).not.toHaveBeenCalled();
    expect(harness.controller.getState()).toEqual({
      kind: "unsupported",
      reason: "service-worker-unavailable",
      busy: null,
    });
  });

  it("keeps_the_local_disable_when_clear_all_fails_and_retries_the_delete", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    await harness.controller.setAuthToken(TOKEN);
    harness.spies.deleteAllPushSubscriptions.mockRejectedValueOnce(
      new ApiError(500, "server error"),
    );

    // Act
    await harness.controller.clearAllDevices();

    // Assert
    expect(harness.subscription()).toBeNull();
    expect(harness.savedId()).toBeNull();
    expect(harness.controller.getState()).toMatchObject({
      kind: "sync-failed",
      operation: { kind: "clear-all" },
      localSubscribed: false,
      busy: null,
    });

    // Act
    await harness.controller.retry();

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "not-subscribed",
      busy: null,
    });
    expect(harness.spies.deleteAllPushSubscriptions).toHaveBeenCalledTimes(2);
  });
});

describe("PushController token changes", () => {
  it("aborts_the_old_sync_and_runs_a_new_one_with_the_new_token", async () => {
    // Arrange
    const harness = createHarness({
      subscription: { endpoint: "https://push.example/current" },
      savedId: "sub-1",
    });
    let startedOld: () => void = () => {};
    const oldStarted = new Promise<void>((resolve) => {
      startedOld = resolve;
    });
    harness.spies.syncPushSubscription.mockImplementation(
      (token, _id, _payload, signal) => {
        if (token === "old-token") {
          startedOld();
          return new Promise<PushSubscriptionSettings>((_resolve, reject) => {
            signal?.addEventListener("abort", () => reject(abortError()));
          });
        }
        return Promise.resolve(settingsWith("sub-1"));
      },
    );

    // Act
    const first = harness.controller.setAuthToken("old-token");
    await oldStarted;
    const second = harness.controller.setAuthToken("new-token");
    await Promise.all([first, second]);

    // Assert
    expect(harness.controller.getState()).toEqual({
      kind: "enabled",
      settings: settingsWith("sub-1"),
      busy: null,
    });
    expect(harness.spies.syncPushSubscription).toHaveBeenNthCalledWith(
      2,
      "new-token",
      "sub-1",
      expect.any(Object),
      expect.any(AbortSignal),
    );
    expect(harness.spies.registerPushSubscription).not.toHaveBeenCalled();
  });
});
