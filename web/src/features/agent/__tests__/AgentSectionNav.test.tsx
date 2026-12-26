import { describe, it, expect, vi, afterEach, type Mock } from "vitest";
import { render, screen, fireEvent, waitFor, cleanup } from "@testing-library/react";
import { AgentSectionNav } from "../AgentSectionNav";
import type { AgentProfile, AgentPulse, SleepOutlook } from "../../../shared/api/types";
import type { AgentView } from "../../../app/router";

const PROFILE: AgentProfile = {
  id: "lyre",
  label: "Lyre",
  is_default: true,
  reasoning_effort: null,
  llm: [
    {
      channel: null,
      provider: "sakura",
      model: "Kimi-K2.6",
      provider_source: "agent",
      model_source: "agent",
    },
  ],
  bindings: { discord_bot: null, telegram_bot: null },
  prompt_sources: {
    soul: { scope: "agent", path: "agents/lyre/SOUL.md", chars: 2100 },
    rules: [],
    secret: { path: "agents/lyre/SECRET.md", exists: false },
    memory: { episodic: 8000, semantic: 400 },
    skills: 3,
  },
};

const PULSE: AgentPulse = {
  enabled: true,
  error: null,
  timezone: "Asia/Tokyo",
  default_delivery: { channel: "discord", external_chat_id: "123" },
  intentions: [
    {
      id: "morning",
      enabled: true,
      schedule: { kind: "daily", at: "09:00" },
      attention: "Check calendar.",
      delivery: null,
      target: { channel: "discord", session_key: "chat:1" },
      next: { state: "scheduled", at: new Date(Date.now() + 2 * 3_600_000).toISOString() },
      recent_runs: [],
    },
    {
      id: "evening",
      enabled: true,
      schedule: { kind: "daily", at: "21:00" },
      attention: "Wrap up.",
      delivery: null,
      target: { channel: "discord", session_key: "chat:1" },
      next: { state: "scheduled", at: new Date(Date.now() + 5 * 3_600_000).toISOString() },
      recent_runs: [{ id: "evening-fail", status: "failed", output_kind: null, started_at: new Date().toISOString() }],
    },
  ],
};

const OUTLOOK: SleepOutlook = {
  scheduler_enabled: true,
  targeted: true,
  next_check_at: new Date(Date.now() + 3 * 3_600_000).toISOString(),
  pending_messages: 41,
  threshold: 64,
};

let tokenSeq = 0;

function renderNav(
  section: Parameters<typeof AgentSectionNav>[0]["section"],
  {
    pulse = PULSE,
    outlook = OUTLOOK,
    onChangeView = vi.fn<(view: AgentView) => void>(),
  }: {
    pulse?: AgentPulse;
    outlook?: SleepOutlook;
    onChangeView?: Mock<(view: AgentView) => void>;
  } = {},
) {
  vi.stubGlobal(
    "fetch",
    vi.fn().mockImplementation((input: RequestInfo | URL) => {
      const url = new URL(String(input), "http://localhost");
      if (url.pathname.endsWith("/profile")) {
        return Promise.resolve({ ok: true, json: () => Promise.resolve({ ok: true, profile: PROFILE }) });
      }
      if (url.pathname.endsWith("/pulse")) {
        return Promise.resolve({ ok: true, json: () => Promise.resolve({ ok: true, pulse }) });
      }
      if (url.pathname.endsWith("/sleep/next")) {
        return Promise.resolve({ ok: true, json: () => Promise.resolve({ ok: true, outlook }) });
      }
      return Promise.resolve({ ok: true, json: () => Promise.resolve({ ok: true, runs: [], has_more: false }) });
    }),
  );
  render(
    <AgentSectionNav
      agentId="lyre"
      // A distinct token per render keeps the module-level query cache isolated.
      authToken={`nav-${++tokenSeq}`}
      section={section}
      onChangeView={onChangeView}
    />,
  );
  return onChangeView;
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("AgentSectionNav", () => {
  it("lists_grouped_sections_with_context_and_autonomy_summaries", async () => {
    // Arrange / Act
    renderNav("overview");

    // Assert
    const nav = screen.getByRole("navigation", { name: "Agent sections" });
    const titles = Array.from(nav.querySelectorAll(".context-title")).map((title) => title.textContent);
    expect(titles).toEqual(["Overview", "Soul", "Rules", "Secret", "Memory", "Skills", "Activity", "Pulse"]);
    const groups = Array.from(nav.querySelectorAll(".section-title")).map((heading) => heading.textContent);
    expect(groups).toEqual(["Context", "Autonomy"]);
    await waitFor(() => expect(nav.querySelectorAll(".context-sub")).toHaveLength(8));
    const summaries = Array.from(nav.querySelectorAll(".context-sub")).map((sub) => sub.textContent);
    expect(summaries).toEqual([
      "Kimi-K2.6",
      "agents/lyre/SOUL.md",
      "None",
      "Not created",
      "8.4k chars · Sleep 41/65",
      "3 available",
      "1 needs attention",
      "2 of 2 active",
    ]);
  });

  it("reports_a_pulse_parse_error_in_activity_and_pulse_summaries", async () => {
    // Arrange / Act
    renderNav("activity", {
      pulse: { ...PULSE, enabled: null, error: "bad yaml", default_delivery: null, intentions: [] },
    });

    // Assert
    const nav = screen.getByRole("navigation", { name: "Agent sections" });
    await waitFor(() => {
      const activity = screen.getByRole("button", { name: /Activity/ });
      const pulse = screen.getByRole("button", { name: /Pulse/ });
      expect(activity.querySelector(".context-sub")?.textContent).toBe("PULSE.yaml error");
      expect(pulse.querySelector(".context-sub")?.textContent).toBe("PULSE.yaml error");
      expect(nav.querySelectorAll(".dot-error")).toHaveLength(3);
    });
  });

  it("marks_the_current_section_and_reports_view_selection", () => {
    // Arrange
    const onChangeView = renderNav("memory");

    // Act
    fireEvent.click(screen.getByRole("button", { name: /Activity/ }));

    // Assert
    expect(screen.getByRole("button", { current: "page" }).textContent).toContain("Memory");
    expect(onChangeView).toHaveBeenCalledWith({ section: "activity", run: null });
  });
});
