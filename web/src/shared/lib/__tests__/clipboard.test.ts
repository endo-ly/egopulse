import { afterEach, describe, expect, it, vi } from "vitest";
import { copyText } from "../clipboard";

describe("copyText", () => {
  const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
  const originalExecCommand = Object.getOwnPropertyDescriptor(document, "execCommand");

  afterEach(() => {
    if (originalClipboard) {
      Object.defineProperty(navigator, "clipboard", originalClipboard);
    } else {
      delete (navigator as { clipboard?: unknown }).clipboard;
    }
    if (originalExecCommand) {
      Object.defineProperty(document, "execCommand", originalExecCommand);
    } else {
      delete (document as { execCommand?: unknown }).execCommand;
    }
  });

  it("uses_async_clipboard_api_when_available", async () => {
    // Arrange
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    // Act
    const ok = await copyText("hello");

    // Assert
    expect(ok).toBe(true);
    expect(writeText).toHaveBeenCalledWith("hello");
  });

  it("falls_back_to_exec_command_when_clipboard_api_is_missing", async () => {
    // Arrange
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    const execCommand = vi.fn().mockReturnValue(true);
    Object.defineProperty(document, "execCommand", {
      configurable: true,
      value: execCommand,
    });

    // Act
    const ok = await copyText("fallback");

    // Assert
    expect(ok).toBe(true);
    expect(execCommand).toHaveBeenCalledWith("copy");
  });

  it("falls_back_to_exec_command_when_clipboard_api_rejects", async () => {
    // Arrange
    const writeText = vi.fn().mockRejectedValue(new Error("denied"));
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });
    const execCommand = vi.fn().mockReturnValue(true);
    Object.defineProperty(document, "execCommand", {
      configurable: true,
      value: execCommand,
    });

    // Act
    const ok = await copyText("retry");

    // Assert
    expect(ok).toBe(true);
    expect(writeText).toHaveBeenCalledWith("retry");
    expect(execCommand).toHaveBeenCalledWith("copy");
  });

  it("returns_false_when_both_paths_fail", async () => {
    // Arrange
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    const execCommand = vi.fn().mockReturnValue(false);
    Object.defineProperty(document, "execCommand", {
      configurable: true,
      value: execCommand,
    });

    // Act
    const ok = await copyText("nope");

    // Assert
    expect(ok).toBe(false);
  });
});
