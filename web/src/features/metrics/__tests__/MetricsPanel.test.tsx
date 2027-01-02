import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";

import type { MetricsReport, RuntimeStatus } from "../../../shared/api/metrics";
import { MetricsPanel } from "../MetricsPanel";

const mocks = vi.hoisted(() => ({
  useRuntimeStatus: vi.fn(),
  useMetricsReport: vi.fn(),
}));

vi.mock("../metricsQuery", () => ({
  useRuntimeStatus: mocks.useRuntimeStatus,
  useMetricsReport: mocks.useMetricsReport,
}));

const status: RuntimeStatus = {
  ok: true,
  version: "1",
  uptime_secs: 10,
  db: { ok: true },
  accepting_inputs: true,
  shutdown_started: false,
  channels: {},
  mcp: { connected: [], failed: [] },
  bash_sandbox: { enabled: true },
  active_turns: 0,
};

function reportWithTools(count: number): MetricsReport {
  return {
    range: {
      key: "7d",
      start: "2026-01-01T00:00:00Z",
      end: "2026-01-08T00:00:00Z",
      bucket: "day",
      timezone: "UTC",
    },
    agent: null,
    usage: {
      totals: {
        tokens: 0,
        input_tokens: 0,
        output_tokens: 0,
        cached_input_tokens: 0,
        cache_reported_input_tokens: 0,
        llm_calls: 0,
      },
      previous_tokens: 0,
      series: [],
      by_kind: [],
      by_model: [],
      pulse_intentions: [],
      pulse_unattributed: { input_tokens: 0, output_tokens: 0 },
    },
    reliability: {
      turns: {
        total: 0,
        previous_total: 0,
        completed: 0,
        failed: 0,
        cancelled: 0,
        uncertain: 0,
        running: 0,
        duration_p50_ms: null,
        duration_p95_ms: null,
      },
      turn_failure_kinds: [],
      tools: Array.from({ length: count }, (_, index) => ({
        tool: `tool-${index}`,
        calls: 5,
        failed: 1,
      })),
      tool_failure_kinds: [],
      runs: {
        pulse: { total: 0, failed: 0 },
        sleep: { total: 0, failed: 0, partial_failure: 0 },
      },
      recent_failures: [],
    },
    agents: [],
  };
}

describe("MetricsPanel", () => {
  beforeEach(() => {
    mocks.useRuntimeStatus.mockReturnValue({ data: status, loading: false, error: null });
    mocks.useMetricsReport.mockReturnValue({
      data: reportWithTools(12),
      loading: false,
      error: null,
    });
  });

  it("limits_failing_tools_to_ten_and_expands_the_rest", () => {
    // Arrange
    render(
      <MetricsPanel
        authToken="token"
        agents={[]}
        filters={{ range: "7d", agentId: null }}
        onChangeFilters={() => {}}
        onOpenAgent={() => {}}
        onOpenSession={() => {}}
        onOpenRun={() => {}}
      />,
    );
    const card = screen.getByText("Tools with failures").closest(".metrics-card") as HTMLElement;
    expect(card.querySelectorAll("tbody tr")).toHaveLength(10);
    const toggle = screen.getByRole("button", { name: "Show all (12 tools)" });
    expect(toggle.getAttribute("aria-expanded")).toBe("false");

    // Act
    fireEvent.click(toggle);

    // Assert
    expect(card.querySelectorAll("tbody tr")).toHaveLength(12);
    expect(card.textContent).toContain("tool-11");
    expect(screen.getByRole("button", { name: "Show less" }).getAttribute("aria-expanded")).toBe(
      "true",
    );
  });
});
