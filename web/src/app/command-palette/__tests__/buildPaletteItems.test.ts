import { describe, expect, it, vi } from "vitest";
import { buildPaletteItems } from "../buildPaletteItems";
import type { ChatMessage, SessionEntry } from "../../../shared/api/types";

const noopActions = {
  close: vi.fn(),
  navigate: vi.fn(),
  selectAgent: vi.fn(),
  selectSession: vi.fn(),
  newSession: vi.fn(),
  refresh: vi.fn(),
  jumpToMessage: vi.fn(),
};

const messages: ChatMessage[] = [
  {
    id: "m1",
    sender_id: "user",
    sender_kind: "user",
    content: "hello world",
    timestamp: "2026-07-04T00:00:00.000Z",
    message_kind: "text",
  },
  {
    id: "m2",
    sender_id: "lyre",
    sender_kind: "assistant",
    content: "the deploy finished successfully",
    timestamp: "2026-07-04T00:00:01.000Z",
    message_kind: "tool_call",
  },
];

describe("buildPaletteItems", () => {
  it("navigation_lists_every_screen", () => {
    // Arrange / Act
    const items = buildPaletteItems({
      agents: [],
      sessions: [],
      selectedAgent: "",
      query: "",
      messages: [],
      actions: noopActions,
    });

    // Assert
    const navigation = items
      .filter((item) => item.section === "Navigation")
      .map((item) => [item.label, item.disabled === true]);
    expect(navigation).toEqual([
      ["Go to Chat", false],
      ["Go to Agent", false],
      ["Go to Metrics", false],
      ["Go to Config", false],
    ]);
  });

  it("no_message_items_without_query", () => {
    const items = buildPaletteItems({
      agents: [],
      sessions: [],
      selectedAgent: "",
      query: "",
      messages,
      actions: noopActions,
    });

    expect(items.filter((item) => item.section === "Messages")).toHaveLength(0);
  });

  it("message_items_match_query_and_jump_to_index", () => {
    const actions = { ...noopActions };
    const items = buildPaletteItems({
      agents: [],
      sessions: [],
      selectedAgent: "",
      query: "world",
      messages,
      actions,
    });

    const messageItems = items.filter((item) => item.section === "Messages");
    expect(messageItems).toHaveLength(1);
    expect(messageItems[0].label).toBe("hello world");

    messageItems[0].onSelect();
    expect(actions.jumpToMessage).toHaveBeenCalledWith(0);
    expect(actions.close).toHaveBeenCalled();
  });

  it("session_items_use_the_display_name_and_skip_archived", () => {
    // Arrange
    const sessions: SessionEntry[] = [
      {
        session_key: "chat:1",
        chat_id: 1,
        name: "Design",
        channel: "web",
        agent_id: "lyre",
        last_message_time: 200,
        last_message_preview: "hello",
        archived: false,
        pinned: false,
      },
      {
        session_key: "chat:2",
        chat_id: 2,
        name: "Old",
        channel: "web",
        agent_id: "lyre",
        last_message_time: 100,
        last_message_preview: "archived preview",
        archived: true,
        pinned: false,
      },
    ];

    // Act
    const items = buildPaletteItems({
      agents: [],
      sessions,
      selectedAgent: "lyre",
      query: "",
      messages: [],
      actions: noopActions,
    });

    // Assert
    const sessionItems = items.filter((item) => item.section === "Sessions");
    expect(sessionItems.map((item) => item.label)).toEqual(["Design"]);
  });

  it("message_items_skip_tool_calls", () => {
    const items = buildPaletteItems({
      agents: [],
      sessions: [],
      selectedAgent: "",
      query: "deploy",
      messages,
      actions: noopActions,
    });

    expect(items.filter((item) => item.section === "Messages")).toHaveLength(0);
  });

  it("message_items_scan_newest_first_and_cap_the_results", () => {
    // Arrange
    const many: ChatMessage[] = Array.from({ length: 25 }, (_, index) => ({
      id: `m${index}`,
      sender_id: "lyre",
      sender_kind: "assistant",
      content: `needle ${index}`,
      timestamp: "2026-07-04T00:00:00.000Z",
      message_kind: "text",
    }));
    const actions = { ...noopActions };

    // Act
    const items = buildPaletteItems({
      agents: [],
      sessions: [],
      selectedAgent: "",
      query: "needle",
      messages: many,
      actions,
    });

    // Assert
    const messageItems = items.filter((item) => item.section === "Messages");
    expect(messageItems).toHaveLength(20);
    expect(messageItems[0].label).toBe("needle 24");
    expect(messageItems[19].label).toBe("needle 5");
    messageItems[0].onSelect();
    expect(actions.jumpToMessage).toHaveBeenCalledWith(24);
  });

  it("session_items_limit_five_without_query_and_include_all_when_searching", () => {
    // Arrange
    const sessions: SessionEntry[] = [
      ...Array.from({ length: 5 }, (_, index) => ({
        session_key: `chat:${index}`,
        chat_id: index + 1,
        name: `Chat ${index + 1}`,
        channel: "web",
        agent_id: "lyre",
        last_message_time: 100 - index,
        last_message_preview: "hello",
        archived: false,
        pinned: false,
      })),
      {
        session_key: "chat:5",
        chat_id: 6,
        name: "Needle target",
        channel: "web",
        agent_id: "lyre",
        last_message_time: 1,
        last_message_preview: "hello",
        archived: false,
        pinned: false,
      },
      {
        session_key: "chat:6",
        chat_id: 7,
        name: "Needle archived",
        channel: "web",
        agent_id: "lyre",
        last_message_time: 1,
        last_message_preview: "hello",
        archived: true,
        pinned: false,
      },
      {
        session_key: "chat:7",
        chat_id: 8,
        name: "Needle other agent",
        channel: "web",
        agent_id: "ace",
        last_message_time: 1,
        last_message_preview: "hello",
        archived: false,
        pinned: false,
      },
    ];
    const base = {
      agents: [],
      sessions,
      selectedAgent: "lyre",
      messages: [],
      actions: noopActions,
    };

    // Act
    const empty = buildPaletteItems({ ...base, query: "" });
    const searched = buildPaletteItems({ ...base, query: "Needle" });

    // Assert
    const emptyLabels = empty
      .filter((item) => item.section === "Sessions")
      .map((item) => item.label);
    expect(emptyLabels).toEqual(["Chat 1", "Chat 2", "Chat 3", "Chat 4", "Chat 5"]);
    const searchedLabels = searched
      .filter((item) => item.section === "Sessions")
      .map((item) => item.label);
    expect(searchedLabels).toContain("Needle target");
    expect(searchedLabels).not.toContain("Needle archived");
    expect(searchedLabels).not.toContain("Needle other agent");
  });
});
