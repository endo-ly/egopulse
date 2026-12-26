import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { PushState } from "../../../shared/push/controller";
import { NotificationsSection } from "../NotificationsSection";

const pushMock = vi.hoisted(() => ({
  state: { kind: "checking" } as { kind: string },
  controller: {
    enable: vi.fn(),
    disable: vi.fn(),
    clearAllDevices: vi.fn(),
    updateSettings: vi.fn(),
    sendTest: vi.fn(),
    retry: vi.fn(),
  },
}));

vi.mock("../../../shared/push/instance", () => ({
  pushController: pushMock.controller,
}));
vi.mock("../../../shared/push/usePushState", () => ({
  usePushState: () => pushMock.state,
}));

const SETTINGS = {
  id: "sub-1",
  notify_turn_completed: true,
  notify_turn_failed: true,
  notify_pulse: false,
  show_preview: false,
};

function setState(state: PushState) {
  pushMock.state = state;
}

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  vi.restoreAllMocks();
});

describe("NotificationsSection", () => {
  it("shows_progress_and_keeps_all_devices_disabled_while_checking", () => {
    // Arrange
    setState({ kind: "checking" });

    // Act
    render(<NotificationsSection />);

    // Assert
    expect(screen.getByText("Checking this device…")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Enable notifications" })).toBeNull();
    expect(
      (screen.getByRole("button", { name: "Turn off all devices" }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);
    expect(screen.getByText(/lock screen/)).toBeTruthy();
    expect(screen.getByText(/change the auth token/)).toBeTruthy();
  });

  it("explains_service_worker_unavailability_without_install_guidance", () => {
    // Arrange
    setState({ kind: "unsupported", reason: "service-worker-unavailable", busy: null });

    // Act
    render(<NotificationsSection />);

    // Assert
    expect(screen.getByText("This browser does not support service workers.")).toBeTruthy();
    expect(screen.queryByText(/Home Screen/)).toBeNull();
    expect(screen.queryByRole("button", { name: "Enable notifications" })).toBeNull();
    expect(
      (screen.getByRole("button", { name: "Turn off all devices" }) as HTMLButtonElement)
        .disabled,
    ).toBe(false);
  });

  it.each([
    ["push-manager-unavailable", "This browser does not support Web Push."],
    ["notifications-unavailable", "This browser does not support system notifications."],
  ] as const)("shows_install_guidance_for_%s", (reason, message) => {
    // Arrange
    setState({ kind: "unsupported", reason, busy: null });

    // Act
    render(<NotificationsSection />);

    // Assert
    expect(screen.getByText(message)).toBeTruthy();
    expect(screen.getByText(/Home Screen/)).toBeTruthy();
  });

  it("does_not_show_install_guidance_for_an_insecure_context", () => {
    // Arrange
    setState({ kind: "unsupported", reason: "insecure-context", busy: null });

    // Act
    render(<NotificationsSection />);

    // Assert
    expect(
      screen.getByText("Notifications need a secure connection (HTTPS or localhost)."),
    ).toBeTruthy();
    expect(screen.queryByText(/Home Screen/)).toBeNull();
  });

  it("offers_enable_when_not_subscribed_and_disables_it_while_enabling", () => {
    // Arrange
    setState({ kind: "not-subscribed", busy: null });
    const { rerender } = render(<NotificationsSection />);

    // Act
    fireEvent.click(screen.getByRole("button", { name: "Enable notifications" }));

    // Assert
    expect(pushMock.controller.enable).toHaveBeenCalledTimes(1);

    // Act: becomes busy while enabling.
    setState({ kind: "not-subscribed", busy: "enabling" });
    rerender(<NotificationsSection />);

    // Assert: previous content stays visible, the action is disabled.
    expect(screen.getByText("Enabling notifications…")).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: "Enable notifications" }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);
  });

  it("explains_denied_permission_without_an_enable_button", () => {
    // Arrange
    setState({ kind: "denied", busy: null });

    // Act
    render(<NotificationsSection />);

    // Assert
    expect(screen.getByText(/blocked in this browser/)).toBeTruthy();
    expect(screen.getByText(/browser settings/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Enable notifications" })).toBeNull();
    expect(screen.getByRole("button", { name: "Turn off all devices" })).toBeTruthy();
  });

  it("edits_settings_and_runs_device_actions_when_enabled", () => {
    // Arrange
    setState({ kind: "enabled", settings: SETTINGS, busy: null });
    render(<NotificationsSection />);

    // Act / Assert
    const completed = screen.getByRole("checkbox", {
      name: "Turn completed",
    }) as HTMLInputElement;
    expect(completed.checked).toBe(true);
    expect((screen.getByRole("checkbox", { name: "Pulse" }) as HTMLInputElement).checked).toBe(
      false,
    );

    fireEvent.click(screen.getByRole("checkbox", { name: "Show preview" }));
    expect(pushMock.controller.updateSettings).toHaveBeenCalledWith({ show_preview: true });

    fireEvent.click(screen.getByRole("button", { name: "Send test notification" }));
    expect(pushMock.controller.sendTest).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "Turn off notifications" }));
    expect(pushMock.controller.disable).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "Turn off all devices" }));
    expect(pushMock.controller.clearAllDevices).toHaveBeenCalledTimes(1);
  });

  it("keeps_settings_rows_visible_and_disabled_while_saving_or_testing", () => {
    // Arrange
    setState({ kind: "enabled", settings: SETTINGS, busy: "updating-settings" });
    const { rerender } = render(<NotificationsSection />);

    // Assert: settings stay on screen, all controls are disabled.
    expect((screen.getByRole("checkbox", { name: "Turn completed" }) as HTMLInputElement).disabled).toBe(
      true,
    );
    expect(
      (screen.getByRole("button", { name: "Send test notification" }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);
    expect(
      (screen.getByRole("button", { name: "Turn off notifications" }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);
    expect(
      (screen.getByRole("button", { name: "Turn off all devices" }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);
    expect(screen.getByText("Saving notification settings…")).toBeTruthy();

    // Act: test notification in progress.
    setState({ kind: "enabled", settings: SETTINGS, busy: "sending-test" });
    rerender(<NotificationsSection />);

    // Assert
    expect(screen.getByText("Sending a test notification…")).toBeTruthy();
    expect(screen.getByRole("checkbox", { name: "Pulse" })).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: "Send test notification" }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);
  });

  it("shows_settings_and_retry_actions_when_a_setting_update_fails", () => {
    // Arrange
    setState({
      kind: "sync-failed",
      operation: {
        kind: "update-settings",
        patch: { notify_pulse: false },
        settings: SETTINGS,
      },
      message: "server error",
      localSubscribed: true,
      busy: null,
    });
    render(<NotificationsSection />);

    // Assert
    expect(screen.getByRole("alert").textContent).toContain("Could not update notification settings.");
    expect(screen.getByRole("alert").textContent).toContain("server error");
    expect(
      (screen.getByRole("checkbox", { name: "Turn completed" }) as HTMLInputElement).disabled,
    ).toBe(true);

    // Act
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(pushMock.controller.retry).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "Turn off notifications" }));
    expect(pushMock.controller.disable).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: "Turn off all devices" })).toBeTruthy();
  });

  it("shows_settings_when_a_test_notification_fails", () => {
    // Arrange
    setState({
      kind: "sync-failed",
      operation: { kind: "test", settings: SETTINGS },
      message: "bad gateway",
      localSubscribed: true,
      busy: null,
    });

    // Act
    render(<NotificationsSection />);

    // Assert
    expect(screen.getByRole("alert").textContent).toContain("Could not send a test notification.");
    expect(screen.getByRole("checkbox", { name: "Turn failed" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Try again" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Turn off notifications" })).toBeTruthy();
  });

  it("says_notifications_are_off_when_local_disable_succeeded_before_the_server_failed", () => {
    // Arrange
    setState({
      kind: "sync-failed",
      operation: { kind: "clear-all" },
      message: "server error",
      localSubscribed: false,
      busy: null,
    });
    render(<NotificationsSection />);

    // Act / Assert
    expect(screen.getByText("Notifications are off on this device.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Turn off notifications" })).toBeNull();
    expect(screen.getByRole("button", { name: "Try again" })).toBeTruthy();
  });
});
