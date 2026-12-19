import { describe, it, expect } from "vitest";
import {
  AGENT_ACTIVITY,
  AGENT_OVERVIEW,
  AGENT_PULSE,
  buildRoutePath,
  parseRoute,
  resetAgentViewSelection,
  type AgentView,
  type AppRoute,
} from "../router";

describe("router", () => {
  it("router_parses_chat_and_global_paths", () => {
    // Arrange / Act / Assert
    expect(parseRoute("/")).toEqual({ tab: "chat", agentId: "", sessionKey: null });
    expect(parseRoute("/agents/lyre/chat")).toEqual({
      tab: "chat",
      agentId: "lyre",
      sessionKey: null,
    });
    expect(parseRoute("/agents/lyre/chat/s/web-chat")).toEqual({
      tab: "chat",
      agentId: "lyre",
      sessionKey: "web-chat",
    });
    expect(parseRoute("/metrics")).toEqual({ tab: "metrics" });
    expect(parseRoute("/config")).toEqual({ tab: "config", section: "general" });
    expect(parseRoute("/config/providers")).toEqual({ tab: "config", section: "providers" });
    expect(parseRoute("/config/web-fetch")).toEqual({ tab: "config", section: "web-fetch" });
  });

  it("router_parses_agent_sections_and_autonomy_views", () => {
    // Arrange
    const cases: [string, AgentView][] = [
      ["/agents/lyre", AGENT_OVERVIEW],
      ["/agents/lyre/soul", { section: "soul" }],
      ["/agents/lyre/rules", { section: "rules" }],
      ["/agents/lyre/secret", { section: "secret" }],
      ["/agents/lyre/memory", { section: "memory" }],
      ["/agents/lyre/skills", { section: "skills" }],
      ["/agents/lyre/activity", AGENT_ACTIVITY],
      ["/agents/lyre/activity/runs/sleep/run-123", { section: "activity", run: { kind: "sleep", id: "run-123" } }],
      ["/agents/lyre/activity/runs/pulse/run-9", { section: "activity", run: { kind: "pulse", id: "run-9" } }],
      ["/agents/lyre/pulse", AGENT_PULSE],
      ["/agents/lyre/pulse/morning", { section: "pulse", intentionId: "morning" }],
    ];

    // Act / Assert
    for (const [path, view] of cases) {
      expect(parseRoute(path), path).toEqual({ tab: "agent", agentId: "lyre", view });
    }
  });

  it("router_rejects_paths_that_do_not_map_to_a_view", () => {
    // Arrange
    const invalid = [
      "/agents",
      "/agents//chat",
      "/agents/lyre/chat/s/",
      "/agents/lyre/chat/extra",
      "/agents/lyre/config",
      "/agents/lyre/schedule",
      "/agents/lyre/schedule/pulse",
      "/agents/lyre/sleep",
      "/agents/lyre/overview",
      "/agents/lyre/memory/semantic",
      "/agents/lyre/soul/extra",
      "/agents/lyre/pulse/morning/extra",
      "/agents/lyre/activity/runs/r1",
      "/agents/lyre/activity/runs/chat/r1",
      "/agents/lyre/activity/runs/pulse/r1/extra",
      "/agents/lyre/activity/extra",
      "/metrics/extra",
      "/config/general",
      "/config/unknown",
      "/config/agents/lyre",
      "/nope",
    ];

    // Act / Assert
    for (const path of invalid) {
      expect(parseRoute(path), path).toBeNull();
    }
  });

  it("router_builds_paths_round_trip", () => {
    // Arrange
    const paths = [
      "/",
      "/agents/lyre/chat",
      "/agents/lyre/chat/s/web-chat",
      "/agents/lyre",
      "/agents/lyre/soul",
      "/agents/lyre/rules",
      "/agents/lyre/secret",
      "/agents/lyre/skills",
      "/agents/lyre/memory",
      "/agents/lyre/activity",
      "/agents/lyre/activity/runs/sleep/r1",
      "/agents/lyre/activity/runs/pulse/r2",
      "/agents/lyre/pulse",
      "/agents/lyre/pulse/morning",
      "/metrics",
      "/config",
      "/config/agents",
      "/config/yaml",
    ];

    // Act / Assert
    for (const path of paths) {
      const route = parseRoute(path);
      expect(route, path).not.toBeNull();
      expect(buildRoutePath(route!)).toBe(path);
    }
  });

  it("router_resets_only_agent_specific_detail_selections", () => {
    // Arrange / Act / Assert
    expect(resetAgentViewSelection({ section: "soul" })).toEqual({ section: "soul" });
    expect(resetAgentViewSelection({ section: "memory" })).toEqual({ section: "memory" });
    expect(resetAgentViewSelection({ section: "activity", run: { kind: "pulse", id: "r1" } })).toEqual(
      AGENT_ACTIVITY,
    );
    expect(resetAgentViewSelection({ section: "pulse", intentionId: "morning" })).toEqual(AGENT_PULSE);
  });

  it("router_cannot_represent_agent_scoped_routes_without_an_agent", () => {
    // Arrange
    const routes: AppRoute[] = [
      { tab: "chat", agentId: "", sessionKey: "s1" },
      { tab: "agent", agentId: "", view: AGENT_OVERVIEW },
    ];

    // Act / Assert
    // Without an agent, chat collapses to the boot view ("/") only when no
    // session is selected; other agent-scoped routes have no representation.
    expect(buildRoutePath({ tab: "chat", agentId: "", sessionKey: null })).toBe("/");
    for (const route of routes) {
      expect(buildRoutePath(route)).toBeNull();
    }
  });
});
