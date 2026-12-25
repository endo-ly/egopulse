import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setUnsavedChanges } from "../../shared/lib/unsaved";
import { WebUI } from "../WebUI";

// The screens themselves fetch and stream; this test only exercises how the
// shell wires navigation, so each screen renders as a marker.
vi.mock("../../features/chat/ChatTab", () => ({ ChatTab: () => <div>chat screen</div> }));
vi.mock("../../features/agent/AgentPanel", () => ({
  AgentPanel: ({
    view,
    onChangeView,
  }: {
    view: { section: string };
    onChangeView: (view: { section: string; intentionId?: string | null }) => void;
  }) => (
    <div>
      agent screen:{view.section}
      <button type="button" onClick={() => onChangeView({ section: "rules" })}>
        open rules
      </button>
    </div>
  ),
}));
vi.mock("../../features/agent/outlook", () => ({
  hasAttention: () => false,
  useAgentOutlook: () => ({
    pulse: { data: undefined, loading: false, error: null },
    sleep: { data: undefined, loading: false, error: null },
    lastSleep: { data: undefined, loading: false, error: null },
  }),
}));
vi.mock("../../features/config/ConfigPanel", () => ({
  ConfigPanel: ({ onOpenPulse }: { onOpenPulse: (agentId: string) => void }) => (
    <div>
      config screen
      <button type="button" onClick={() => onOpenPulse("lyre")}>
        open pulse
      </button>
    </div>
  ),
}));
vi.mock("../../features/config/ConfigSectionNav", () => ({
  ConfigSectionNav: () => <div>config nav</div>,
}));
vi.mock("../../features/chat/useChatTransport", () => ({
  useChatTransport: () => ({
    connectionState: "open",
    state: { messages: [], waitingRuns: [] },
    sendMessage: vi.fn(),
  }),
}));
vi.mock("../../features/chat/useChatHistory", () => ({
  useChatHistory: () => ({
    messages: [],
    error: null,
    invalidate: vi.fn(),
    loadOlder: vi.fn(),
    retryOlder: vi.fn(),
    loadingOlder: false,
    olderError: null,
    atHistoryStart: true,
    loadSeq: 0,
  }),
}));
vi.mock("../../shared/hooks/useAgentAvatars", () => ({ useAgentAvatars: () => ({}) }));
vi.mock("../../shared/hooks/useUnreadSessions", () => ({ useUnreadSessions: () => new Set() }));
vi.mock("../../shared/api/auth", () => ({
  AuthRequiredError: class AuthRequiredError extends Error {},
  loadAuthToken: () => "token",
  persistAuthToken: vi.fn(),
}));
vi.mock("../../shared/api/agents", () => ({
  fetchAgents: async () => [{ id: "lyre", label: "Lyre", is_default: true, voice_enabled: false }],
}));
vi.mock("../../shared/api/sessions", () => ({
  createSessionKey: () => "draft:1",
  fetchSessions: async () => [
    {
      session_key: "chat:1",
      chat_id: 1,
      name: "Design chat",
      channel: "web",
      agent_id: "lyre",
      last_message_preview: "hi",
      last_message_time: 1,
      archived: false,
      pinned: false,
    },
  ],
  updateSession: vi.fn(),
}));

function stubServiceWorkerContainer() {
  const listeners = new Set<(event: MessageEvent) => void>();
  const container = {
    addEventListener: vi.fn((type: string, listener: (event: MessageEvent) => void) => {
      if (type === "message") listeners.add(listener);
    }),
    removeEventListener: vi.fn((type: string, listener: (event: MessageEvent) => void) => {
      if (type === "message") listeners.delete(listener);
    }),
  };
  Object.defineProperty(globalThis.navigator, "serviceWorker", {
    configurable: true,
    value: container,
  });
  return {
    dispatch(data: unknown, ports: { postMessage: (data: unknown) => void }[] = []) {
      for (const listener of [...listeners]) {
        listener({ data, ports } as unknown as MessageEvent);
      }
    },
  };
}

function queryActiveChatId(serviceWorker: ReturnType<typeof stubServiceWorkerContainer>) {
  const port = { postMessage: vi.fn() };
  act(() => {
    serviceWorker.dispatch({ type: "egopulse:active-chat-query" }, [port]);
  });
  return (port.postMessage.mock.calls[0]?.[0] as { chat_id: number | null } | undefined)?.chat_id;
}

describe("WebUI", () => {
  beforeEach(() => {
    globalThis.history.replaceState({}, "", "/agents/lyre/activity");
  });

  afterEach(() => {
    cleanup();
    setUnsavedChanges("config-form", false);
    setUnsavedChanges("agent-file", false);
    Reflect.deleteProperty(globalThis.navigator, "serviceWorker");
  });

  it("opens the chat screen when a session is picked from the command palette", async () => {
    // Arrange: the Agent Activity screen is showing.
    render(<WebUI />);
    await screen.findByText("agent screen:activity");

    // Act: pick a session in the palette.
    fireEvent.click(screen.getByRole("button", { name: /open command palette/i }));
    fireEvent.click(await screen.findByText("Design chat"));

    // Assert: the chat screen takes over and the URL follows it, instead of
    // the Activity route being restored under the new selection.
    expect(await screen.findByText("chat screen")).toBeTruthy();
    expect(globalThis.location.pathname).toBe("/agents/lyre/chat/s/chat:1");
  });

  it("asks_before_opening_an_agent_screen_from_config", async () => {
    // Arrange: Config is showing with an unsaved form open.
    globalThis.history.replaceState({}, "", "/config");
    setUnsavedChanges("config-form", true);
    const confirm = vi.spyOn(globalThis, "confirm").mockReturnValue(false);
    render(<WebUI />);
    await screen.findByText("config screen");

    // Act: open Pulse from the Config screen.
    fireEvent.click(screen.getByRole("button", { name: "open pulse" }));

    // Assert: the draft is not discarded and the screen stays put.
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(screen.getByText("config screen")).toBeTruthy();
    expect(globalThis.location.pathname).toBe("/config");

    // Act: accept the discard.
    confirm.mockReturnValue(true);
    fireEvent.click(screen.getByRole("button", { name: "open pulse" }));

    // Assert: the navigation now goes through to Agent Pulse.
    expect(await screen.findByText("agent screen:pulse")).toBeTruthy();
    expect(globalThis.location.pathname).toBe("/agents/lyre/pulse");
    confirm.mockRestore();
  });

  it("asks_before_switching_agent_sections_with_unsaved_prompt_edit", async () => {
    // Arrange: the Agent screen shows a section with an unsaved edit.
    globalThis.history.replaceState({}, "", "/agents/lyre/soul");
    setUnsavedChanges("agent-file", true);
    const confirm = vi.spyOn(globalThis, "confirm").mockReturnValue(false);
    render(<WebUI />);
    await screen.findByText("agent screen:soul");

    // Act: switch to another section and refuse the discard.
    fireEvent.click(screen.getByRole("button", { name: "open rules" }));

    // Assert: the draft and the URL stay put.
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(globalThis.location.pathname).toBe("/agents/lyre/soul");

    // Act: accept the discard.
    confirm.mockReturnValue(true);
    fireEvent.click(screen.getByRole("button", { name: "open rules" }));

    // Assert: the section changes.
    await waitFor(() => expect(globalThis.location.pathname).toBe("/agents/lyre/rules"));
    confirm.mockRestore();
  });

  it("asks_before_starting_a_new_session_with_unsaved_prompt_edit", async () => {
    // Arrange: the Agent screen shows a section with an unsaved edit.
    globalThis.history.replaceState({}, "", "/agents/lyre/soul");
    setUnsavedChanges("agent-file", true);
    const confirm = vi.spyOn(globalThis, "confirm").mockReturnValue(false);
    render(<WebUI />);
    await screen.findByText("agent screen:soul");

    const startNewSession = async () => {
      fireEvent.click(screen.getByRole("button", { name: /open command palette/i }));
      // The palette can show the same action under Recent after the first use.
      fireEvent.click((await screen.findAllByText("New Session"))[0]);
    };

    // Act: refuse to discard the draft.
    await startNewSession();

    // Assert: the editor stays mounted.
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(globalThis.location.pathname).toBe("/agents/lyre/soul");
    expect(screen.getByText("agent screen:soul")).toBeTruthy();

    // Act: accept the discard.
    confirm.mockReturnValue(true);
    await startNewSession();

    // Assert: the new session replaces the screen.
    expect(await screen.findByText("chat screen")).toBeTruthy();
    expect(globalThis.location.pathname).toBe("/agents/lyre/chat/s/draft:1");
    confirm.mockRestore();
  });

  it("answers_active_chat_queries_from_the_current_screen_state", async () => {
    // Arrange: a web chat is displayed.
    globalThis.history.replaceState({}, "", "/agents/lyre/chat/s/chat:1");
    const serviceWorker = stubServiceWorkerContainer();
    render(<WebUI />);
    await screen.findByText("chat screen");

    // Assert: the query uses the displayed session, not the notification URL.
    expect(queryActiveChatId(serviceWorker)).toBe(1);

    // Act: a push message navigates away to Config.
    act(() => {
      serviceWorker.dispatch({ type: "egopulse:navigate", path: "/config" });
    });
    await screen.findByText("config screen");
    expect(globalThis.location.pathname).toBe("/config");

    // Assert: no chat is displayed any more.
    expect(queryActiveChatId(serviceWorker)).toBeNull();

    // Act: another push message navigates back to the session.
    act(() => {
      serviceWorker.dispatch({
        type: "egopulse:navigate",
        path: "/agents/lyre/chat/s/chat:1",
      });
    });
    await screen.findByText("chat screen");

    // Assert: the current chat id is answered again.
    expect(globalThis.location.pathname).toBe("/agents/lyre/chat/s/chat:1");
    expect(queryActiveChatId(serviceWorker)).toBe(1);
  });

  it("asks_before_navigating_from_a_push_message_with_unsaved_edits", async () => {
    // Arrange: the chat is displayed with unsaved edits in a form.
    globalThis.history.replaceState({}, "", "/agents/lyre/chat/s/chat:1");
    const serviceWorker = stubServiceWorkerContainer();
    setUnsavedChanges("config-form", true);
    const confirm = vi.spyOn(globalThis, "confirm").mockReturnValue(false);
    render(<WebUI />);
    await screen.findByText("chat screen");

    // Act: a push navigation is refused.
    act(() => {
      serviceWorker.dispatch({ type: "egopulse:navigate", path: "/config" });
    });

    // Assert: the draft is kept and the screen stays put.
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(screen.getByText("chat screen")).toBeTruthy();
    expect(globalThis.location.pathname).toBe("/agents/lyre/chat/s/chat:1");

    // Act: accept the discard.
    confirm.mockReturnValue(true);
    act(() => {
      serviceWorker.dispatch({ type: "egopulse:navigate", path: "/config" });
    });

    // Assert: the navigation now goes through.
    expect(await screen.findByText("config screen")).toBeTruthy();
    expect(globalThis.location.pathname).toBe("/config");
    confirm.mockRestore();
  });

  it("keeps_a_config_edit_when_history_moves_between_sections", async () => {
    // Arrange: Config is showing with an unsaved form open.
    globalThis.history.replaceState({}, "", "/config");
    setUnsavedChanges("config-form", true);
    const confirm = vi.spyOn(globalThis, "confirm").mockReturnValue(false);
    render(<WebUI />);
    await screen.findByText("config screen");

    // Act: go back/forward to another section of the same page.
    globalThis.history.pushState({}, "", "/config/providers");
    globalThis.dispatchEvent(new PopStateEvent("popstate"));

    // Assert: the form is not discarded, so no prompt is shown.
    expect(confirm).not.toHaveBeenCalled();
    expect(screen.getByText("config screen")).toBeTruthy();
    await waitFor(() => expect(globalThis.location.pathname).toBe("/config/providers"));
    confirm.mockRestore();
  });
});
