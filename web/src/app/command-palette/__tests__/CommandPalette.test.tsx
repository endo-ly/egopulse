import { describe, it, expect, vi } from "vitest";
import { render, fireEvent } from "@testing-library/react";
import { CommandPalette } from "../CommandPalette";
import type { AgentEntry, SessionEntry } from "../../../shared/api/types";

const noop = () => {};

const agents: AgentEntry[] = [
  { id: "lyre", label: "Lyre", is_default: true, voice_enabled: false },
  { id: "ace", label: "Ace", is_default: false, voice_enabled: false },
];

const sessions: SessionEntry[] = [
  { session_key: "chat:1", chat_id: 1, name: "Web Chat", channel: "web", agent_id: "lyre", last_message_time: 0, last_message_preview: "hello", archived: false, pinned: false },
];

describe("CommandPalette", () => {
  it("command_palette_opens_and_shows_input", () => {
    const { container } = render(
      <CommandPalette
        open={true}
        onClose={noop}
        agents={agents}
        sessions={sessions}
        selectedAgent="lyre"
        onNavigate={noop}
        onSelectAgent={noop}
        onSelectSession={noop}
        onNewSession={noop}
        onRefresh={noop}
      />,
    );

    const overlay = container.querySelector(".palette-overlay");
    expect(overlay).toBeTruthy();

    const input = container.querySelector(".palette-input") as HTMLInputElement;
    expect(input).toBeTruthy();
  });

  it("command_palette_escape_closes", () => {
    const onClose = vi.fn();
    render(
      <CommandPalette
        open={true}
        onClose={onClose}
        agents={agents}
        sessions={sessions}
        selectedAgent="lyre"
        onNavigate={noop}
        onSelectAgent={noop}
        onSelectSession={noop}
        onNewSession={noop}
        onRefresh={noop}
      />,
    );

    globalThis.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    expect(onClose).toHaveBeenCalled();
  });

  it("command_palette_backdrop_click_closes", () => {
    const onClose = vi.fn();
    const { container } = render(
      <CommandPalette
        open={true}
        onClose={onClose}
        agents={agents}
        sessions={sessions}
        selectedAgent="lyre"
        onNavigate={noop}
        onSelectAgent={noop}
        onSelectSession={noop}
        onNewSession={noop}
        onRefresh={noop}
      />,
    );

    const overlay = container.querySelector(".palette-overlay") as HTMLElement;
    fireEvent.click(overlay);
    expect(onClose).toHaveBeenCalled();
  });

  it("command_palette_renders_all_sections", () => {
    const { container } = render(
      <CommandPalette
        open={true}
        onClose={noop}
        agents={agents}
        sessions={sessions}
        selectedAgent="lyre"
        onNavigate={noop}
        onSelectAgent={noop}
        onSelectSession={noop}
        onNewSession={noop}
        onRefresh={noop}
      />,
    );

    const sectionTitles = container.querySelectorAll(".palette-section-title");
    const titles = Array.from(sectionTitles).map((t) => t.textContent);
    expect(titles).toContain("Quick Actions");
    expect(titles).toContain("Navigation");
    expect(titles).toContain("Agents");
    expect(titles).toContain("Sessions");
    expect(titles).not.toContain("Schedule Runs");

    const agentItems = container.querySelectorAll(".palette-item");
    const labels = Array.from(agentItems).map((i) => i.textContent?.trim());
    expect(labels?.some((l) => l?.includes("New Session"))).toBe(true);
    expect(labels?.some((l) => l?.includes("Ace"))).toBe(true);
    expect(labels?.some((l) => l?.includes("Web Chat"))).toBe(true);
  });

  it("palette_recent_reads_from_localstorage", () => {
    localStorage.setItem(
      "egopulse.paletteHistory",
      JSON.stringify([
        { id: "nav-chat", label: "Go to Chat", section: "Navigation" },
        { id: "qa-refresh", label: "Refresh current tab", section: "Quick Actions" },
      ]),
    );

    const { container } = render(
      <CommandPalette
        open={true}
        onClose={noop}
        agents={agents}
        sessions={sessions}
        selectedAgent="lyre"
        onNavigate={noop}
        onSelectAgent={noop}
        onSelectSession={noop}
        onNewSession={noop}
        onRefresh={noop}
      />,
    );

    const sectionTitles = container.querySelectorAll(".palette-section-title");
    const titles = Array.from(sectionTitles).map((t) => t.textContent);
    expect(titles).toContain("Recent");

    const recentSection = Array.from(sectionTitles).find((t) => t.textContent === "Recent");
    const recentItems = recentSection?.parentElement?.querySelectorAll(".palette-item");
    expect(recentItems?.length).toBe(2);
  });

  it("command_palette_filter_narrows_results", () => {
    const { container } = render(
      <CommandPalette
        open={true}
        onClose={noop}
        agents={agents}
        sessions={sessions}
        selectedAgent="lyre"
        onNavigate={noop}
        onSelectAgent={noop}
        onSelectSession={noop}
        onNewSession={noop}
        onRefresh={noop}
      />,
    );

    const input = container.querySelector(".palette-input") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "Ace" } });

    const items = container.querySelectorAll(".palette-item");
    const labels = Array.from(items).map((i) => i.textContent?.trim());
    expect(labels?.some((l) => l?.includes("Ace"))).toBe(true);
    expect(labels?.some((l) => l?.includes("New Session"))).toBe(false);
  });

  it("palette_message_search_jumps_to_message", () => {
    const onJumpToMessage = vi.fn();
    const onClose = vi.fn();
    const { container } = render(
      <CommandPalette
        open={true}
        onClose={onClose}
        agents={agents}
        sessions={sessions}
        selectedAgent="lyre"
        messages={[
          {
            id: "m1",
            sender_id: "lyre",
            sender_kind: "assistant",
            content: "the build passed",
            timestamp: "2026-07-04T00:00:01.000Z",
            message_kind: "text",
          },
        ]}
        onNavigate={noop}
        onSelectAgent={noop}
        onSelectSession={noop}
        onNewSession={noop}
        onRefresh={noop}
        onJumpToMessage={onJumpToMessage}
      />,
    );

    const input = container.querySelector(".palette-input") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "build" } });

    const messageItem = Array.from(
      container.querySelectorAll(".palette-item"),
    ).find((i) => i.textContent?.includes("the build passed"));
    expect(messageItem).toBeTruthy();

    fireEvent.keyDown(input, { key: "Enter" });
    expect(onJumpToMessage).toHaveBeenCalledWith(0);
    expect(onClose).toHaveBeenCalled();
  });

  it("command_palette_searches_sessions_beyond_the_first_five", () => {
    // Arrange
    const manySessions: SessionEntry[] = Array.from({ length: 6 }, (_, index) => ({
      session_key: `chat:${index}`,
      chat_id: index + 1,
      name: index === 5 ? "Deep dive" : `Chat ${index + 1}`,
      channel: "web",
      agent_id: "lyre",
      last_message_time: 100 - index,
      last_message_preview: "hello",
      archived: false,
      pinned: false,
    }));
    const { container } = render(
      <CommandPalette
        open={true}
        onClose={noop}
        agents={agents}
        sessions={manySessions}
        selectedAgent="lyre"
        onNavigate={noop}
        onSelectAgent={noop}
        onSelectSession={noop}
        onNewSession={noop}
        onRefresh={noop}
      />,
    );
    const input = container.querySelector(".palette-input") as HTMLInputElement;

    // Act
    fireEvent.change(input, { target: { value: "Deep dive" } });

    // Assert
    const labels = Array.from(container.querySelectorAll(".palette-item-label")).map(
      (item) => item.textContent,
    );
    expect(labels).toContain("Deep dive");
  });
});
