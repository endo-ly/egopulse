import { describe, it, expect, vi } from "vitest";
import { render, fireEvent } from "@testing-library/react";
import { ToolCard } from "../ToolCard";
import type { ToolEventData } from "../../../shared/api/types";

function evt(overrides: Partial<ToolEventData>): ToolEventData {
  return {
    name: "read",
    state: "success",
    input: { path: "file.ts" },
    output: "file contents",
    duration_ms: 120,
    ...overrides,
  };
}

describe("ToolCard", () => {
  it("tool_card_pending_shows_tool_name_running_and_spinner", () => {
    const { container } = render(
      <ToolCard event={evt({ state: "pending", name: "read", input: { path: "a.ts" } })} />,
    );
    const summary = container.querySelector(".tool-card-summary");
    expect(summary?.textContent).toContain("read a.ts");
    expect(summary?.textContent).toContain("running");
    expect(container.querySelector(".tool-card-pending")).toBeTruthy();
    const spinner = container.querySelector(".spinner");
    expect(spinner).toBeTruthy();
  });

  it("tool_card_pending_shows_elapsed_seconds", () => {
    // Arrange
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-03T10:00:04.000Z"));

    try {
      // Act
      const { container } = render(
        <ToolCard
          event={evt({ state: "pending", name: "bash", input: { command: "sleep 5" } })}
          startedAt="2026-07-03T10:00:00.000Z"
        />,
      );

      // Assert
      expect(container.querySelector(".tool-card-duration")?.textContent).toBe("4s");
    } finally {
      vi.useRealTimers();
    }
  });

  it("tool_card_success_shows_summary_and_formatted_duration", () => {
    const { container } = render(
      <ToolCard event={evt({ state: "success", duration_ms: 1500 })} />,
    );
    const summary = container.querySelector(".tool-card-summary");
    expect(summary?.textContent).toContain("read");
    expect(summary?.textContent).toContain("file.ts");
    expect(summary?.getAttribute("title")).toBe("read file.ts");
    const duration = container.querySelector(".tool-card-duration");
    expect(duration?.textContent).toBe("1.5s");
  });

  it("tool_card_summarizes_grep_edit_pulse_speak_and_read_offset", () => {
    // Arrange & Act
    const grepCard = render(
      <ToolCard
        event={evt({
          name: "grep",
          input: { pattern: "foo", path: "src/", glob: "*.rs" },
        })}
      />,
    );
    const editCard = render(
      <ToolCard
        event={evt({
          name: "edit",
          input: {
            path: "a.ts",
            edits: [
              { oldText: "a", newText: "b" },
              { oldText: "c", newText: "d" },
            ],
          },
        })}
      />,
    );
    const pulseCard = render(
      <ToolCard
        event={evt({
          name: "pulse",
          input: { op: "update", id: "morning_review" },
        })}
      />,
    );
    const readCard = render(
      <ToolCard
        event={evt({
          name: "read",
          input: { path: "notes.md", offset: 42 },
        })}
      />,
    );
    const speakCard = render(
      <ToolCard
        event={evt({
          name: "speak",
          input: { caption: "greeting", text: "good morning" },
        })}
      />,
    );

    // Assert
    expect(grepCard.container.querySelector(".tool-card-summary")?.textContent).toBe(
      'grep "foo" in src/ (*.rs)',
    );
    expect(editCard.container.querySelector(".tool-card-summary")?.textContent).toBe(
      "edit a.ts (2 edits)",
    );
    expect(pulseCard.container.querySelector(".tool-card-summary")?.textContent).toBe(
      "pulse update morning_review",
    );
    expect(readCard.container.querySelector(".tool-card-summary")?.textContent).toBe(
      "read notes.md:42",
    );
    expect(speakCard.container.querySelector(".tool-card-summary")?.textContent).toBe(
      'speak "good morning"',
    );
  });

  it("tool_card_initial_error_stays_collapsed_until_clicked", () => {
    const { container } = render(
      <ToolCard
        event={evt({
          name: "bash",
          state: "error",
          error_kind: "exec_error",
          input: { command: "rake assets:precompile" },
          output: "Error: something failed badly",
        })}
      />,
    );
    const header = container.querySelector(".tool-card-header") as HTMLElement;
    expect(header.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector(".tool-card-body")).toBeNull();
    expect(container.querySelector(".tool-card-error")).toBeTruthy();
    expect(container.querySelector(".tool-card-summary")?.textContent).toBe(
      "bash rake assets:precompile",
    );
    const errBadge = container.querySelector(".tool-card-error-badge");
    expect(errBadge).toBeTruthy();

    fireEvent.click(header);

    expect(header.getAttribute("aria-expanded")).toBe("true");
    const labels = Array.from(
      container.querySelectorAll(".tool-card-section-label"),
    ).map((el) => el.textContent);
    expect(labels).toEqual(["Command", "Error · exec_error"]);
  });

  it("tool_card_uncertain_renders_interrupted_badge_and_starts_collapsed", () => {
    // Act
    const { container } = render(
      <ToolCard
        event={evt({
          name: "bash",
          state: "uncertain",
          input: { command: "cargo test" },
          output: "interrupted before the result was recorded",
        })}
      />,
    );

    // Assert
    const header = container.querySelector(".tool-card-header") as HTMLElement;
    expect(header.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector(".tool-card-body")).toBeNull();
    expect(container.querySelector(".tool-card-uncertain")).toBeTruthy();
    expect(container.querySelector(".tool-card-uncertain-badge")?.textContent).toContain(
      "interrupted",
    );

    fireEvent.click(header);

    const labels = Array.from(
      container.querySelectorAll(".tool-card-section-label"),
    ).map((el) => el.textContent);
    expect(labels).toEqual(["Command", "Status"]);
  });

  it("tool_card_edit_renders_diff_viewer_and_hides_empty_output", () => {
    // Act
    const { container } = render(
      <ToolCard
        event={evt({
          name: "edit",
          state: "success",
          input: {
            path: "app.css",
            edits: [{ oldText: "old line", newText: "new line" }],
          },
          output: "",
        })}
        defaultExpanded
      />,
    );

    // Assert
    expect(container.querySelector(".diff-container")).toBeTruthy();
    expect(container.querySelector(".tool-card-io")).toBeNull();
  });

  it("tool_card_output_copy_button_copies_output", async () => {
    // Arrange
    const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      writable: true,
      value: { writeText },
    });

    try {
      const { container } = render(
        <ToolCard
          event={evt({ name: "read", input: { path: "a.txt" }, output: "hello output" })}
          defaultExpanded
        />,
      );

      // Act
      const copyBtn = container.querySelector(".code-block-copy") as HTMLButtonElement;
      fireEvent.click(copyBtn);
      await new Promise((r) => setTimeout(r, 0));

      // Assert
      expect(writeText).toHaveBeenCalledWith("hello output");
      expect(copyBtn.textContent).toBe("Copied");
    } finally {
      if (originalClipboard) {
        Object.defineProperty(navigator, "clipboard", originalClipboard);
      } else {
        delete (navigator as { clipboard?: unknown }).clipboard;
      }
    }
  });

  it("tool_card_error_transition_stays_collapsed", () => {
    const { container, rerender } = render(
      <ToolCard event={evt({ state: "pending" })} defaultExpanded={false} />,
    );
    const header = container.querySelector(".tool-card-header") as HTMLElement;
    expect(header.getAttribute("aria-expanded")).toBe("false");

    rerender(<ToolCard event={evt({ state: "error" })} defaultExpanded={false} />);

    expect(header.getAttribute("aria-expanded")).toBe("false");
  });

  it("tool_card_header_toggles_expansion", () => {
    const { container } = render(
      <ToolCard event={evt({ state: "success" })} defaultExpanded={false} />,
    );
    const header = container.querySelector(".tool-card-header") as HTMLElement;
    expect(header.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector(".tool-card-body")).toBeFalsy();

    fireEvent.click(header);

    const headerAfter = container.querySelector(".tool-card-header") as HTMLElement;
    expect(headerAfter.getAttribute("aria-expanded")).toBe("true");
    expect(container.querySelector(".tool-card-body")).toBeTruthy();
  });
});
