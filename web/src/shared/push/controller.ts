import { ApiError } from "../api/errors";
import type {
  PushSettingsPatch,
  PushSubscriptionPayload,
  PushSubscriptionSettings,
  PushTestStatus,
} from "../api/push";
import { decodeBase64Url } from "./encoding";

export type PushUnsupportedReason =
  | "insecure-context"
  | "service-worker-unavailable"
  | "push-manager-unavailable"
  | "notifications-unavailable";

export type PushBusyOperation =
  | "enabling"
  | "disabling"
  | "clearing-all"
  | "updating-settings"
  | "sending-test"
  | "retrying";

export type PushOperation =
  | { kind: "sync" }
  | { kind: "recreate" }
  | { kind: "enable" }
  | {
      kind: "update-settings";
      patch: PushSettingsPatch;
      settings: PushSubscriptionSettings;
    }
  | { kind: "test"; settings: PushSubscriptionSettings }
  | { kind: "disable" }
  | { kind: "clear-all" };

type PushSettledState =
  | { kind: "unsupported"; reason: PushUnsupportedReason }
  | { kind: "denied" }
  | { kind: "not-subscribed" }
  | { kind: "enabled"; settings: PushSubscriptionSettings }
  | {
      kind: "sync-failed";
      operation: PushOperation;
      message: string;
      localSubscribed: boolean;
    };

type PushIdleState = { kind: "checking" } | PushSettledState;

export type PushState = { kind: "checking" } | (PushSettledState & { busy: PushBusyOperation | null });

export interface PushSubscriptionHandle {
  endpoint: string;
  keys: { p256dh: string; auth: string };
  applicationServerKey: Uint8Array | null;
  unsubscribe(): Promise<void>;
}

export interface PushPlatform {
  isSecureContext(): boolean;
  hasServiceWorker(): boolean;
  hasPushManager(): boolean;
  hasNotification(): boolean;
  getPermission(): NotificationPermission;
  requestPermission(): Promise<NotificationPermission>;
  registerServiceWorker(): Promise<void>;
  getSubscription(): Promise<PushSubscriptionHandle | null>;
  subscribe(applicationServerKey: Uint8Array): Promise<PushSubscriptionHandle>;
  loadSubscriptionId(): string | null;
  saveSubscriptionId(id: string | null): void;
}

export type PushApi = typeof import("../api/push");

interface RunContext {
  token: string;
  signal: AbortSignal;
  operation: PushOperation;
}

type RunMode = PushBusyOperation | "checking";

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function isNotFound(error: unknown): boolean {
  return error instanceof ApiError && error.status === 404;
}

function payloadOf(subscription: PushSubscriptionHandle): PushSubscriptionPayload {
  return {
    endpoint: subscription.endpoint,
    keys: {
      p256dh: subscription.keys.p256dh,
      auth: subscription.keys.auth,
    },
  };
}

function matchesKey(subscription: PushSubscriptionHandle, key: Uint8Array): boolean {
  const current = subscription.applicationServerKey;
  if (!current || current.length !== key.length) return false;
  for (let index = 0; index < key.length; index += 1) {
    if (current[index] !== key[index]) return false;
  }
  return true;
}

function settle(idle: PushIdleState): PushState {
  return idle.kind === "checking" ? idle : { ...idle, busy: null };
}

export class PushController {
  private state: PushState = { kind: "checking" };
  private readonly listeners = new Set<() => void>();
  private authToken = "";
  private epoch = 0;
  private queue: Promise<void> = Promise.resolve();
  private abortController: AbortController | null = null;

  constructor(
    private readonly platform: PushPlatform,
    private readonly api: PushApi,
  ) {}

  getState = (): PushState => this.state;

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  setAuthToken(token: string): Promise<void> {
    const normalized = token.trim();
    if (normalized === this.authToken) return Promise.resolve();
    this.authToken = normalized;
    this.epoch += 1;
    this.abortCurrent();
    return this.run({ kind: "sync" }, "checking");
  }

  enable(): Promise<void> {
    const state = this.state;
    if (state.kind !== "not-subscribed" || state.busy !== null) return Promise.resolve();
    return this.run({ kind: "enable" }, "enabling");
  }

  disable(): Promise<void> {
    const state = this.state;
    if (
      (state.kind !== "enabled" && state.kind !== "sync-failed") ||
      state.busy !== null
    ) {
      return Promise.resolve();
    }
    return this.run({ kind: "disable" }, "disabling");
  }

  clearAllDevices(): Promise<void> {
    if (this.state.kind === "checking" || this.state.busy !== null) {
      return Promise.resolve();
    }
    return this.run({ kind: "clear-all" }, "clearing-all");
  }

  updateSettings(patch: PushSettingsPatch): Promise<void> {
    const state = this.state;
    if (state.kind !== "enabled" || state.busy !== null) return Promise.resolve();
    if (Object.keys(patch).length === 0) return Promise.resolve();
    return this.run(
      { kind: "update-settings", patch, settings: state.settings },
      "updating-settings",
    );
  }

  sendTest(): Promise<void> {
    const state = this.state;
    if (state.kind !== "enabled" || state.busy !== null) return Promise.resolve();
    return this.run({ kind: "test", settings: state.settings }, "sending-test");
  }

  retry(): Promise<void> {
    const state = this.state;
    if (state.kind !== "sync-failed" || state.busy !== null) return Promise.resolve();
    return this.run(state.operation, "retrying");
  }

  private setState(state: PushState): void {
    this.state = state;
    for (const listener of this.listeners) listener();
  }

  private setBusy(operation: PushBusyOperation): void {
    const state = this.state;
    if (state.kind === "checking") return;
    this.setState({ ...state, busy: operation });
  }

  private enqueue(task: () => Promise<void>): Promise<void> {
    const run = this.queue.then(task, task).catch(() => {});
    this.queue = run;
    return run;
  }

  private run(operation: PushOperation, mode: RunMode): Promise<void> {
    const token = this.authToken;
    const epoch = this.epoch;
    if (mode === "checking") this.setState({ kind: "checking" });
    else this.setBusy(mode);
    return this.enqueue(async () => {
      if (epoch !== this.epoch) return;
      const controller = new AbortController();
      this.abortController = controller;
      const ctx: RunContext = { token, signal: controller.signal, operation };
      try {
        const idle = await this.perform(ctx, ctx.operation);
        if (epoch !== this.epoch) return;
        this.setState(settle(idle));
      } catch (error) {
        if (epoch !== this.epoch) return;
        const localSubscribed = await this.isLocalSubscribed();
        if (epoch !== this.epoch) return;
        this.setState({
          kind: "sync-failed",
          operation: ctx.operation,
          message: errorMessage(error),
          localSubscribed,
          busy: null,
        });
      } finally {
        if (this.abortController === controller) this.abortController = null;
      }
    });
  }

  private abortCurrent(): void {
    const controller = this.abortController;
    this.abortController = null;
    controller?.abort();
  }

  private async isLocalSubscribed(): Promise<boolean> {
    if (this.detectUnsupported()) return false;
    try {
      return (await this.platform.getSubscription()) !== null;
    } catch {
      return true;
    }
  }

  private detectUnsupported(): PushUnsupportedReason | null {
    if (!this.platform.isSecureContext()) return "insecure-context";
    if (!this.platform.hasServiceWorker()) return "service-worker-unavailable";
    if (!this.platform.hasPushManager()) return "push-manager-unavailable";
    if (!this.platform.hasNotification()) return "notifications-unavailable";
    return null;
  }

  private baseState(): PushIdleState {
    const unsupported = this.detectUnsupported();
    if (unsupported) return { kind: "unsupported", reason: unsupported };
    if (this.platform.getPermission() === "denied") return { kind: "denied" };
    return { kind: "not-subscribed" };
  }

  private async perform(
    ctx: RunContext,
    operation: PushOperation,
  ): Promise<PushIdleState> {
    switch (operation.kind) {
      case "sync":
        return this.startupOperation(ctx);
      case "recreate":
        return this.recreateOperation(ctx);
      case "enable":
        return this.enableOperation(ctx);
      case "update-settings":
        return this.updateOperation(ctx, operation.patch, operation.settings);
      case "test":
        return this.testOperation(ctx, operation.settings);
      case "disable":
        return this.disableOperation(ctx);
      case "clear-all":
        return this.clearAllOperation(ctx);
    }
  }

  private async startupOperation(ctx: RunContext): Promise<PushIdleState> {
    const unsupported = this.detectUnsupported();
    if (unsupported) return { kind: "unsupported", reason: unsupported };
    if (this.platform.getPermission() === "denied") return { kind: "denied" };
    if (!ctx.token) return { kind: "checking" };

    await this.platform.registerServiceWorker();
    ctx.signal.throwIfAborted();

    const subscription = await this.platform.getSubscription();
    ctx.signal.throwIfAborted();
    const savedId = this.platform.loadSubscriptionId();

    if (!subscription) {
      if (savedId !== null) {
        this.platform.saveSubscriptionId(null);
        await this.deleteServerSubscriptionBestEffort(ctx, savedId);
      }
      return this.baseState();
    }

    if (savedId === null) {
      await subscription.unsubscribe();
      ctx.signal.throwIfAborted();
      this.platform.saveSubscriptionId(null);
      return this.baseState();
    }

    const keyBytes = decodeBase64Url(
      await this.api.fetchVapidPublicKey(ctx.token, ctx.signal),
    );
    ctx.signal.throwIfAborted();

    if (!matchesKey(subscription, keyBytes)) {
      ctx.operation = { kind: "recreate" };
      return this.createAndRegister(ctx, keyBytes);
    }

    try {
      const settings = await this.api.syncPushSubscription(
        ctx.token,
        savedId,
        payloadOf(subscription),
        ctx.signal,
      );
      ctx.signal.throwIfAborted();
      return { kind: "enabled", settings };
    } catch (error) {
      if (ctx.signal.aborted || !isNotFound(error)) throw error;
      await this.removeLocalSubscription(ctx);
      return this.baseState();
    }
  }

  private async recreateOperation(ctx: RunContext): Promise<PushIdleState> {
    const keyBytes = decodeBase64Url(
      await this.api.fetchVapidPublicKey(ctx.token, ctx.signal),
    );
    ctx.signal.throwIfAborted();
    return this.createAndRegister(ctx, keyBytes);
  }

  private async enableOperation(ctx: RunContext): Promise<PushIdleState> {
    if (this.platform.getPermission() === "denied") return { kind: "denied" };
    const permission = await this.platform.requestPermission();
    ctx.signal.throwIfAborted();
    if (permission === "denied") return { kind: "denied" };
    if (permission !== "granted") return this.baseState();

    const keyBytes = decodeBase64Url(
      await this.api.fetchVapidPublicKey(ctx.token, ctx.signal),
    );
    ctx.signal.throwIfAborted();
    return this.createAndRegister(ctx, keyBytes);
  }

  private async createAndRegister(
    ctx: RunContext,
    keyBytes: Uint8Array,
  ): Promise<PushIdleState> {
    let subscription = await this.platform.getSubscription();
    ctx.signal.throwIfAborted();

    if (subscription !== null && !matchesKey(subscription, keyBytes)) {
      await subscription.unsubscribe();
      ctx.signal.throwIfAborted();
      this.platform.saveSubscriptionId(null);
      subscription = null;
    }
    if (subscription === null) {
      subscription = await this.platform.subscribe(keyBytes);
      ctx.signal.throwIfAborted();
    }

    const settings = await this.api.registerPushSubscription(
      ctx.token,
      payloadOf(subscription),
      ctx.signal,
    );
    this.platform.saveSubscriptionId(settings.id);
    ctx.signal.throwIfAborted();
    return { kind: "enabled", settings };
  }

  private async updateOperation(
    ctx: RunContext,
    patch: PushSettingsPatch,
    settings: PushSubscriptionSettings,
  ): Promise<PushIdleState> {
    try {
      const updated = await this.api.updatePushSubscription(
        ctx.token,
        settings.id,
        patch,
        ctx.signal,
      );
      ctx.signal.throwIfAborted();
      return { kind: "enabled", settings: updated };
    } catch (error) {
      if (ctx.signal.aborted || !isNotFound(error)) throw error;
      await this.removeLocalSubscription(ctx);
      return this.baseState();
    }
  }

  private async testOperation(
    ctx: RunContext,
    settings: PushSubscriptionSettings,
  ): Promise<PushIdleState> {
    let status: PushTestStatus;
    try {
      status = await this.api.sendTestPushNotification(
        ctx.token,
        settings.id,
        ctx.signal,
      );
      ctx.signal.throwIfAborted();
    } catch (error) {
      if (ctx.signal.aborted || !isNotFound(error)) throw error;
      await this.removeLocalSubscription(ctx);
      return this.baseState();
    }
    if (status === "sent") return { kind: "enabled", settings };
    await this.removeLocalSubscription(ctx);
    return this.baseState();
  }

  private async disableOperation(ctx: RunContext): Promise<PushIdleState> {
    const id = this.platform.loadSubscriptionId();
    const subscription = await this.platform.getSubscription();
    ctx.signal.throwIfAborted();
    if (subscription !== null) {
      await subscription.unsubscribe();
      ctx.signal.throwIfAborted();
    }
    this.platform.saveSubscriptionId(null);
    if (id !== null) {
      await this.deleteServerSubscriptionBestEffort(ctx, id);
    }
    return this.baseState();
  }

  private async clearAllOperation(ctx: RunContext): Promise<PushIdleState> {
    const unsupported = this.detectUnsupported();
    let localError: unknown = null;
    if (!unsupported) {
      try {
        const subscription = await this.platform.getSubscription();
        ctx.signal.throwIfAborted();
        if (subscription !== null) {
          await subscription.unsubscribe();
          ctx.signal.throwIfAborted();
        }
      } catch (error) {
        if (ctx.signal.aborted) throw error;
        localError = error;
      }
    }
    if (localError === null) this.platform.saveSubscriptionId(null);

    let serverError: unknown = null;
    try {
      await this.api.deleteAllPushSubscriptions(ctx.token, ctx.signal);
      ctx.signal.throwIfAborted();
    } catch (error) {
      if (ctx.signal.aborted) throw error;
      serverError = error;
    }

    if (localError !== null || serverError !== null) {
      const message =
        localError !== null && serverError !== null
          ? `${errorMessage(localError)}; ${errorMessage(serverError)}`
          : errorMessage(localError ?? serverError);
      throw new Error(message);
    }
    return this.baseState();
  }

  private async deleteServerSubscriptionBestEffort(
    ctx: RunContext,
    id: string,
  ): Promise<void> {
    try {
      await this.api.deletePushSubscription(ctx.token, id, ctx.signal);
    } catch (error) {
      if (ctx.signal.aborted) throw error;
      console.warn("push subscription delete failed", {
        subscriptionId: id,
        error: errorMessage(error),
      });
    }
    ctx.signal.throwIfAborted();
  }

  private async removeLocalSubscription(ctx: RunContext): Promise<void> {
    const subscription = await this.platform.getSubscription();
    ctx.signal.throwIfAborted();
    this.platform.saveSubscriptionId(null);
    if (subscription !== null) {
      await subscription.unsubscribe();
      ctx.signal.throwIfAborted();
    }
  }
}
