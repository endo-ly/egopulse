import { afterEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render } from "@testing-library/react";
import { ToolGroup } from "../ToolGroup";
import type { ToolCallItem } from "../toolGroup";

function item(
  id: string,
  name: string,
  state: ToolCallItem["event"]["state"],
  overrides: Partial<ToolCallItem["event"]> = {},
  timestamp = "2026-07-03T10:00:00.000Z",
): ToolCallItem {
  return {
    message: {
      id,
      sender_id: "assistant",
      sender_kind: "tool",
      content: "",
      timestamp,
      message_kind: "tool_call",
    },
    event: {
      name,
      state,
      input: { path: `${id}.ts` },
      output: "ok",
      duration_ms: 50,
      ...overrides,
    },
  };
}

describe("ToolGroup", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("starts_collapsed_even_with_errors_and_summarizes_counts_and_duration", () => {
    // Arrange
    const items = [
      item("t1", "read", "success", { duration_ms: 40 }),
      item("t2", "bash", "error", { duration_ms: 120, input: { command: "rake" } }),
      item("t3", "read", "success", { duration_ms: 60 }),
      item("t4", "bash", "uncertain", { duration_ms: undefined }),
    ];

    // Act
    const { container } = render(<ToolGroup items={items} />);
    const header = container.querySelector(".tool-group-header") as HTMLButtonElement;

    // Assert
    expect(header.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector(".tool-group-body")).toBeNull();
    expect(container.querySelector(".tool-group-summary")?.textContent).toContain(
      "4 tool calls",
    );
    expect(container.querySelector(".tool-group-summary")?.textContent).toContain(
      "read ×2, bash ×2",
    );
    expect(container.querySelector(".tool-card-error-badge")?.textContent).toContain(
      "1 error",
    );
    expect(container.querySelector(".tool-card-uncertain-badge")?.textContent).toContain(
      "1 interrupted",
    );
    expect(container.querySelector(".tool-card-duration")?.textContent).toBe("220ms");

    // Expand reveals inner cards (still individually collapsed)
    fireEvent.click(header);
    expect(header.getAttribute("aria-expanded")).toBe("true");
    expect(container.querySelectorAll(".tool-card")).toHaveLength(4);
    expect(container.querySelectorAll(".tool-card-body")).toHaveLength(0);
  });

  it("shows_active_pending_call_and_live_elapsed_time", () => {
    // Arrange
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-03T10:00:05.000Z"));
    const items = [
      item("t1", "grep", "success", { duration_ms: 20 }, "2026-07-03T10:00:00.000Z"),
      item(
        "t2",
        "bash",
        "pending",
        { duration_ms: undefined, input: { command: "cargo test" } },
        "2026-07-03T10:00:02.000Z",
      ),
    ];

    // Act
    const { container } = render(<ToolGroup items={items} />);

    // Assert
    expect(container.querySelector(".tool-group-summary")?.textContent).toBe(
      "bash cargo test — running… (2/2)",
    );
    expect(container.querySelector(".tool-card-duration")?.textContent).toBe("3s");

    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(container.querySelector(".tool-card-duration")?.textContent).toBe("5s");
  });

  it("reports_completed_count_when_multiple_calls_run_in_parallel", () => {
    // Arrange
    const items = [
      item("t1", "read", "success"),
      item("t2", "grep", "pending", { input: { pattern: "foo" } }),
      item("t3", "find", "pending", { input: { pattern: "*.ts" } }),
    ];

    // Act
    const { container } = render(<ToolGroup items={items} />);

    // Assert
    expect(container.querySelector(".tool-group-summary")?.textContent).toBe(
      'find "*.ts" — running… (1/3 done)',
    );
  });
});
