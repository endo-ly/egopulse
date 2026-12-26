import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, cleanup } from "@testing-library/react";
import { AgentsSection } from "../AgentsSection";
import type { AgentEntry } from "../../../shared/api/types";

const AGENTS: AgentEntry[] = [
  { id: "lyre", label: "Lyre", is_default: true, voice_enabled: false },
  { id: "ace", label: "Ace", is_default: false, voice_enabled: false },
];

const row = (label: string) => screen.getByText(label).closest("button") as HTMLButtonElement;

afterEach(cleanup);

describe("AgentsSection", () => {
  it("marks_the_selected_and_the_default_agent", () => {
    // Arrange / Act
    render(<AgentsSection agents={AGENTS} selectedAgent="ace" onSelectAgent={vi.fn()} />);

    // Assert
    expect(row("Ace").getAttribute("aria-current")).toBe("true");
    expect(row("Lyre").getAttribute("aria-current")).toBeNull();
    expect(row("Lyre").textContent).toContain("Default");
    expect(row("Ace").textContent).not.toContain("Default");
  });

  it("selects_an_agent_on_click", () => {
    // Arrange
    const onSelectAgent = vi.fn();
    render(<AgentsSection agents={AGENTS} selectedAgent="lyre" onSelectAgent={onSelectAgent} />);

    // Act
    fireEvent.click(row("Ace"));

    // Assert
    expect(onSelectAgent).toHaveBeenCalledWith("ace");
  });

  it("shows_a_dot_only_for_agents_with_unread_sessions", () => {
    // Arrange / Act
    render(
      <AgentsSection
        agents={AGENTS}
        selectedAgent="lyre"
        onSelectAgent={vi.fn()}
        unreadAgentIds={new Set(["ace"])}
      />,
    );

    // Assert
    expect(row("Ace").querySelector(".dot-unread")).not.toBeNull();
    expect(row("Lyre").querySelector(".dot")).toBeNull();
  });

  it("shows_the_picture_or_the_first_letter", () => {
    // Arrange / Act
    render(
      <AgentsSection
        agents={AGENTS}
        selectedAgent="lyre"
        onSelectAgent={vi.fn()}
        avatarUrls={{ lyre: "blob:lyre-avatar" }}
      />,
    );

    // Assert
    expect(row("Lyre").querySelector(".avatar img")?.getAttribute("src")).toBe("blob:lyre-avatar");
    expect(row("Ace").querySelector(".avatar")?.textContent).toBe("A");
  });
});
