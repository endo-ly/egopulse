import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render } from "@testing-library/react";

import { Toast } from "../Toast";

describe("Toast", () => {
  let now = 0;

  const advance = (ms: number) => {
    now += ms;
    act(() => {
      vi.advanceTimersByTime(ms);
    });
  };

  beforeEach(() => {
    vi.useFakeTimers();
    now = 0;
    vi.spyOn(performance, "now").mockImplementation(() => now);
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("pauses_while_hovered_and_resumes_with_the_remaining_time", () => {
    // Arrange
    const onClose = vi.fn();
    const { container } = render(
      <Toast tone="error" message="Failed" onClose={onClose} />,
    );
    const toast = container.querySelector(".toast") as HTMLElement;
    advance(3000);

    // Act
    fireEvent.mouseEnter(toast);
    advance(10000);
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.mouseLeave(toast);
    advance(4999);
    expect(onClose).not.toHaveBeenCalled();
    advance(1);

    // Assert
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("restarts_the_full_duration_when_the_tone_changes", () => {
    // Arrange
    const onClose = vi.fn();
    const { rerender } = render(
      <Toast tone="error" message="Failed" onClose={onClose} />,
    );
    advance(7000);

    // Act
    rerender(<Toast tone="info" message="Failed" onClose={onClose} />);
    advance(1000);
    expect(onClose).not.toHaveBeenCalled();
    advance(3000);

    // Assert
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("restarts_the_full_duration_when_the_message_changes", () => {
    // Arrange
    const onClose = vi.fn();
    const { rerender } = render(
      <Toast tone="success" message="Saved" onClose={onClose} />,
    );
    advance(3000);

    // Act
    rerender(<Toast tone="success" message="Saved again" onClose={onClose} />);
    advance(1000);
    expect(onClose).not.toHaveBeenCalled();
    advance(3000);

    // Assert
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("keeps_the_running_timer_when_only_onClose_changes", () => {
    // Arrange
    const first = vi.fn();
    const second = vi.fn();
    const clearTimeoutSpy = vi.spyOn(globalThis, "clearTimeout");
    const { rerender } = render(
      <Toast tone="info" message="Hello" onClose={first} />,
    );
    advance(3000);
    clearTimeoutSpy.mockClear();

    // Act
    rerender(<Toast tone="info" message="Hello" onClose={second} />);
    expect(clearTimeoutSpy).not.toHaveBeenCalled();
    advance(1000);

    // Assert
    expect(second).toHaveBeenCalledTimes(1);
    expect(first).not.toHaveBeenCalled();
  });
});
