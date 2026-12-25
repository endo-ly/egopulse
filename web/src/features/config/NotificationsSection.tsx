import type { PushSettingsPatch, PushSubscriptionSettings } from "../../shared/api/push";
import type {
  PushBusyOperation,
  PushOperation,
  PushState,
  PushUnsupportedReason,
} from "../../shared/push/controller";
import { pushController } from "../../shared/push/instance";
import { usePushState } from "../../shared/push/usePushState";
import { Button } from "../../shared/ui/Button";
import { Spinner } from "../../shared/ui/Spinner";
import { Card, Row, Rows } from "./ConfigCard";

const UNSUPPORTED_REASONS: Record<PushUnsupportedReason, string> = {
  "insecure-context": "Notifications need a secure connection (HTTPS or localhost).",
  "service-worker-unavailable": "This browser does not support service workers.",
  "push-manager-unavailable": "This browser does not support Web Push.",
  "notifications-unavailable": "This browser does not support system notifications.",
};

const BUSY_LABELS: Record<PushBusyOperation, string> = {
  enabling: "Enabling notifications…",
  disabling: "Turning off notifications…",
  "clearing-all": "Turning off notifications on all devices…",
  "updating-settings": "Saving notification settings…",
  "sending-test": "Sending a test notification…",
  retrying: "Retrying…",
};

const INSTALL_GUIDANCE_REASONS: ReadonlySet<PushUnsupportedReason> = new Set([
  "push-manager-unavailable",
  "notifications-unavailable",
]);

const FAILED_PREFIXES: Record<PushOperation["kind"], string> = {
  sync: "Could not sync notifications with the server.",
  recreate: "Could not recreate this device's subscription.",
  enable: "Could not enable notifications.",
  "update-settings": "Could not update notification settings.",
  test: "Could not send a test notification.",
  disable: "Could not turn off notifications on this device.",
  "clear-all": "Could not turn off notifications on all devices.",
};

type SettingKey = keyof PushSettingsPatch;

const SETTINGS: { key: SettingKey; label: string; hint?: string }[] = [
  { key: "notify_turn_completed", label: "Turn completed" },
  { key: "notify_turn_failed", label: "Turn failed" },
  { key: "notify_pulse", label: "Pulse" },
  {
    key: "show_preview",
    label: "Show preview",
    hint: "Off sends a generic message instead of a snippet.",
  },
];

function SettingsRows({
  settings,
  disabled,
}: {
  settings: PushSubscriptionSettings;
  disabled: boolean;
}) {
  return (
    <Rows>
      {SETTINGS.map((setting) => (
        <Row
          key={setting.key}
          label={setting.label}
          value={
            <label className="toggle">
              <input
                type="checkbox"
                aria-label={setting.label}
                disabled={disabled}
                checked={settings[setting.key]}
                onChange={(event) =>
                  void pushController.updateSettings({
                    [setting.key]: event.target.checked,
                  })
                }
              />
              <span>{settings[setting.key] ? "On" : "Off"}</span>
            </label>
          }
          sub={setting.hint}
        />
      ))}
    </Rows>
  );
}

function BusyStatus({ operation }: { operation: PushBusyOperation }) {
  return (
    <div className="notification-status" aria-live="polite">
      <Spinner size="sm" />
      <span>{BUSY_LABELS[operation]}</span>
    </div>
  );
}

function StateBody({ state }: { state: PushState }) {
  if (state.kind === "checking") {
    return (
      <div className="notification-status" aria-live="polite">
        <Spinner size="sm" />
        <span>Checking this device…</span>
      </div>
    );
  }

  const busy = state.busy;
  const disabled = busy !== null;
  const status = busy !== null ? <BusyStatus operation={busy} /> : null;

  switch (state.kind) {
    case "unsupported":
      return (
        <>
          {status}
          <div className="notification-message">
            <p>{UNSUPPORTED_REASONS[state.reason]}</p>
            {INSTALL_GUIDANCE_REASONS.has(state.reason) && (
              <p className="config-card-foot">
                On iPhone and iPad, add this app to the Home Screen and open it from there to
                enable notifications.
              </p>
            )}
          </div>
        </>
      );
    case "not-subscribed":
      return (
        <>
          {status}
          <div className="notification-message">
            <p>Notifications are off on this device.</p>
            <div className="notification-actions">
              <Button
                variant="primary"
                type="button"
                disabled={disabled}
                busy={busy === "enabling"}
                onClick={() => void pushController.enable()}
              >
                Enable notifications
              </Button>
            </div>
          </div>
        </>
      );
    case "denied":
      return (
        <>
          {status}
          <div className="notification-message">
            <p>
              Notifications are blocked in this browser. Allow notifications for this site in
              your browser settings, then reload.
            </p>
          </div>
        </>
      );
    case "enabled":
      return (
        <>
          {status}
          <SettingsRows settings={state.settings} disabled={disabled} />
          <div className="notification-actions">
            <Button
              variant="secondary"
              type="button"
              disabled={disabled}
              busy={busy === "sending-test"}
              onClick={() => void pushController.sendTest()}
            >
              Send test notification
            </Button>
            <Button
              variant="secondary"
              type="button"
              disabled={disabled}
              busy={busy === "disabling"}
              onClick={() => void pushController.disable()}
            >
              Turn off notifications
            </Button>
          </div>
        </>
      );
    case "sync-failed": {
      const operation = state.operation;
      const settings =
        operation.kind === "update-settings" || operation.kind === "test"
          ? operation.settings
          : null;
      return (
        <>
          {status}
          <div className="notification-message">
            <div className="run-error" role="alert">
              {FAILED_PREFIXES[operation.kind]} {state.message}
            </div>
            {!state.localSubscribed && <p>Notifications are off on this device.</p>}
          </div>
          {settings && <SettingsRows settings={settings} disabled />}
          <div className="notification-actions">
            <Button
              variant="secondary"
              type="button"
              disabled={disabled}
              busy={busy === "retrying"}
              onClick={() => void pushController.retry()}
            >
              Try again
            </Button>
            {state.localSubscribed && (
              <Button
                variant="secondary"
                type="button"
                disabled={disabled}
                busy={busy === "disabling"}
                onClick={() => void pushController.disable()}
              >
                Turn off notifications
              </Button>
            )}
          </div>
        </>
      );
    }
  }
}

export function NotificationsSection() {
  const state = usePushState();
  const busy = state.kind === "checking" ? null : state.busy;

  return (
    <div className="config-stack">
      <Card
        title="This device"
        note="Whether notifications appear on the lock screen follows this device's settings. Previews are off by default. If you lose a device, turn off notifications on all devices and change the auth token."
      >
        <StateBody state={state} />
      </Card>
      <Card
        title="All devices"
        note="Turns off notifications on every device registered with this server, including this one."
      >
        <div className="notification-actions">
          <Button
            variant="danger"
            type="button"
            disabled={state.kind === "checking" || busy !== null}
            busy={busy === "clearing-all"}
            onClick={() => void pushController.clearAllDevices()}
          >
            Turn off all devices
          </Button>
        </div>
      </Card>
    </div>
  );
}
