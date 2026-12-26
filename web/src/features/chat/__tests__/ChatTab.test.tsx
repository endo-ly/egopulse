import { afterEach, describe, it, expect, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { ChatTab } from "../ChatTab";
import { releaseSpeechAudio } from "../useMessageSpeech";
import { stubSpeechApi } from "./speechTestUtils";
import type { ChatMessage } from "../../../shared/api/types";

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
    content: "world peace",
    timestamp: "2026-07-04T00:00:01.000Z",
    message_kind: "text",
  },
];
const entries = messages.map((message) => ({ message }));

describe("ChatTab", () => {
  it("chat_tab_renders_timeline_and_composer_without_header", () => {
    const { container } = render(
      <ChatTab channel="web" readOnly={false} />,
    );

    const tab = container.querySelector(".chat-tab");
    expect(tab).toBeTruthy();

    const timeline = tab?.querySelector(".timeline");
    expect(timeline).toBeTruthy();

    const composer = tab?.querySelector(".composer");
    expect(composer).toBeTruthy();

    // The session header was removed; the chat occupies the full height.
    expect(tab?.querySelector(".chat-header")).toBeNull();
  });

  it("chat_tab_shows_read_only_banner_for_non_web_channel", () => {
    const { container } = render(
      <ChatTab channel="discord" readOnly={true} />,
    );

    expect(container.querySelector(".readonly-banner")).toBeTruthy();
    expect(container.querySelector(".composer-form")).toBeNull();
  });

  it("jump_request_flashes_the_target_message_row", () => {
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        entries={entries}
        jumpRequest={{ index: 1, seq: 1 }}
      />,
    );

    const rows = container.querySelectorAll(".timeline-messages > *");
    expect(rows.length).toBe(2);
    expect(rows[1].className).toContain("search-highlight");
    expect(rows[0].className).not.toContain("search-highlight");
  });

  it("waiting_indicator_renders_outside_the_message_list", () => {
    const withWaiting = render(
      <ChatTab channel="web" readOnly={false} entries={entries} waitingForAssistant />,
    );
    expect(withWaiting.container.querySelector(".thinking-dots")).toBeTruthy();
    // The indicator is progress UI, not a message: it renders one extra row
    // without touching the message list itself.
    expect(
      withWaiting.container.querySelectorAll(".timeline-messages > *"),
    ).toHaveLength(3);

    const withoutWaiting = render(
      <ChatTab channel="web" readOnly={false} entries={entries} />,
    );
    expect(withoutWaiting.container.querySelector(".thinking-dots")).toBeNull();
  });

  it("waiting_indicator_shows_the_agent_avatar", () => {
    // Arrange / Act
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        agentId="lyre"
        agentAvatars={{ lyre: "blob:lyre-avatar" }}
        waitingForAssistant
      />,
    );

    // Assert
    const row = container.querySelector(".timeline-messages")?.firstElementChild as HTMLElement;
    expect(row.querySelector(".thinking-dots")).toBeTruthy();
    expect(row.querySelector(".avatar img")?.getAttribute("src")).toBe(
      "blob:lyre-avatar",
    );
  });

  it("waiting_indicator_after_an_assistant_row_does_not_repeat_the_header", () => {
    // Arrange / Act
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        entries={entries}
        agentId="lyre"
        agentAvatars={{ lyre: "blob:lyre-avatar" }}
        waitingForAssistant
      />,
    );

    // Assert: the assistant row above already carries the turn's header.
    const rows = container.querySelectorAll(".timeline-messages > *");
    const waitingRow = rows[rows.length - 1] as HTMLElement;
    expect(waitingRow.querySelector(".thinking-dots")).toBeTruthy();
    expect(waitingRow.querySelector(".message-header")).toBeNull();
  });

  it("tool_row_that_starts_a_turn_shows_the_agent_avatar", () => {
    // Arrange
    const tool: ChatMessage = {
      id: "tool:call-1",
      sender_id: "assistant",
      sender_kind: "assistant",
      content: JSON.stringify({ tool: "read", status: "success", result: "ok" }),
      timestamp: "2026-07-04T00:00:02.000Z",
      message_kind: "tool_call",
    };

    // Act
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        agentId="lyre"
        agentAvatars={{ lyre: "blob:lyre-avatar" }}
        entries={[{ message: messages[0] }, { message: tool }]}
      />,
    );

    // Assert
    const toolRow = container.querySelectorAll(".timeline-messages > *")[1] as HTMLElement;
    expect(toolRow.querySelector(".tool-card")).toBeTruthy();
    expect(toolRow.querySelector(".avatar img")?.getAttribute("src")).toBe(
      "blob:lyre-avatar",
    );
  });

  it("tool_row_under_a_narration_does_not_repeat_the_header", () => {
    // Arrange
    const tool: ChatMessage = {
      id: "tool:call-1",
      sender_id: "assistant",
      sender_kind: "assistant",
      content: JSON.stringify({ tool: "read", status: "success", result: "ok" }),
      timestamp: "2026-07-04T00:00:02.000Z",
      message_kind: "tool_call",
    };

    // Act
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        agentId="lyre"
        agentAvatars={{ lyre: "blob:lyre-avatar" }}
        entries={[
          { message: messages[0] },
          { message: messages[1] },
          { message: tool },
        ]}
      />,
    );

    // Assert: the assistant narration already carries the turn's header.
    const toolRow = container.querySelectorAll(".timeline-messages > *")[2] as HTMLElement;
    expect(toolRow.querySelector(".tool-card")).toBeTruthy();
    expect(toolRow.querySelector(".message-header")).toBeNull();
  });

  it("reply_after_a_tool_row_does_not_repeat_the_header", () => {
    // Arrange
    const tool: ChatMessage = {
      id: "tool:call-1",
      sender_id: "assistant",
      sender_kind: "assistant",
      content: JSON.stringify({ tool: "read", status: "success", result: "ok" }),
      timestamp: "2026-07-04T00:00:02.000Z",
      message_kind: "tool_call",
    };
    const otherRun = { ...messages[1], id: "pulse", pulse: { run_id: "run-1", role: "output" as const, intention_id: null } };

    // Act
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        agentId="lyre"
        entries={[messages[0], tool, messages[1], { ...tool, id: "tool:call-2" }, otherRun].map((message) => ({ message }))}
      />,
    );

    // Assert: the first tool row introduces the turn; a Pulse output is a turn of its own.
    const headers = [...container.querySelectorAll(".timeline-messages > *")].map(
      (row) => row.querySelector(".message-header") !== null,
    );
    expect(headers).toEqual([true, true, false, false, true]);
  });

  it("renders_older_history_progress_and_start_marker", () => {
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        entries={entries}
        loadingOlder
        atHistoryStart
      />,
    );

    expect(container.querySelector(".timeline-older-loading")).toBeTruthy();
    expect(container.querySelector(".timeline-history-start")?.textContent).toContain(
      "Beginning of conversation",
    );
  });

  it("retries_a_failed_older_page", () => {
    // Arrange
    const retry = vi.fn();
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        entries={entries}
        olderError="request failed"
        onRetryOlder={retry}
      />,
    );

    // Act
    const retryButton = container.querySelector(
      ".timeline-older-error button",
    ) as HTMLButtonElement;
    expect(retryButton).toBeTruthy();
    retryButton.click();

    // Assert
    expect(retry).toHaveBeenCalledTimes(1);
  });

  it("send_attachment_success_renders_an_audio_attachment_card", () => {
    // Arrange
    const tool: ChatMessage = {
      id: "tool:call-audio",
      sender_id: "assistant",
      sender_kind: "assistant",
      content: JSON.stringify({
        tool: "send_attachment",
        status: "success",
        result: "Attachment sent successfully",
        input: { attachment_path: "media/reply.mp3", text: "hear this" },
        attachments: [
          {
            id: "00000000-0000-4000-8000-000000000000.mp3",
            filename: "reply.mp3",
            content_type: "audio/mpeg",
            size_bytes: 1234,
          },
        ],
      }),
      timestamp: "2026-07-04T00:00:02.000Z",
      message_kind: "tool_call",
    };

    // Act
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        entries={[{ message: tool }]}
        authToken="token"
      />,
    );

    // Assert
    expect(container.querySelector(".tool-card")).toBeNull();
    expect(container.querySelector(".attachment-card")).toBeTruthy();
    expect(container.querySelector(".attachment-card-title")?.textContent).toBe(
      "reply.mp3",
    );
    expect(container.querySelector(".attachment-card-caption")?.textContent).toBe(
      "hear this",
    );
  });

  it("speak_success_renders_an_attachment_card_with_its_caption", () => {
    // Arrange
    const tool: ChatMessage = {
      id: "tool:call-speak",
      sender_id: "assistant",
      sender_kind: "assistant",
      content: JSON.stringify({
        tool: "speak",
        status: "success",
        result: "Voice message sent.",
        input: { text: "spoken words", caption: "good morning" },
        attachments: [
          {
            id: "00000000-0000-4000-8000-000000000000.wav",
            filename: "lyre-speech.wav",
            content_type: "audio/wav",
            size_bytes: 1234,
          },
        ],
      }),
      timestamp: "2026-07-04T00:00:02.000Z",
      message_kind: "tool_call",
    };

    // Act
    const { container } = render(
      <ChatTab channel="web" readOnly={false} entries={[{ message: tool }]} authToken="token" />,
    );

    // Assert
    expect(container.querySelector(".tool-card")).toBeNull();
    expect(container.querySelector(".attachment-card-title")?.textContent).toBe("lyre-speech.wav");
    expect(container.querySelector(".attachment-card-caption")?.textContent).toBe("good morning");
  });

  it("send_attachment_without_metadata_stays_a_tool_card", () => {
    // Arrange
    const tool: ChatMessage = {
      id: "tool:call-audio",
      sender_id: "assistant",
      sender_kind: "assistant",
      content: JSON.stringify({
        tool: "send_attachment",
        status: "success",
        result: "Attachment sent successfully",
        input: { attachment_path: "media/reply.mp3" },
      }),
      timestamp: "2026-07-04T00:00:02.000Z",
      message_kind: "tool_call",
    };

    // Act
    const { container } = render(
      <ChatTab channel="web" readOnly={false} entries={[{ message: tool }]} />,
    );

    // Assert
    expect(container.querySelector(".attachment-card")).toBeNull();
    expect(container.querySelector(".tool-card")).toBeTruthy();
  });

  it("pulse_trace_send_attachment_renders_an_attachment_card", () => {
    // Arrange: an attachment delivered inside a Pulse activation trace.
    const tool: ChatMessage = {
      id: "tool:call-audio",
      sender_id: "assistant",
      sender_kind: "assistant",
      content: JSON.stringify({
        tool: "send_attachment",
        status: "success",
        result: "Attachment sent successfully",
        input: { attachment_path: "media/reply.mp3" },
        attachments: [
          {
            id: "00000000-0000-4000-8000-000000000000.mp3",
            filename: "reply.mp3",
            content_type: "audio/mpeg",
            size_bytes: 1234,
          },
        ],
      }),
      timestamp: "2026-07-04T00:00:02.000Z",
      message_kind: "tool_call",
      pulse: { run_id: "run-1", role: "step", intention_id: "morning_review" },
    };
    const output: ChatMessage = {
      ...messages[1],
      id: "pulse:run-1:output",
      pulse: { run_id: "run-1", role: "output", intention_id: "morning_review" },
    };

    // Act
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        authToken="token"
        entries={[
          {
            message: output,
            pulseTrace: { intentionId: "morning_review", entries: [tool] },
          },
        ]}
      />,
    );
    fireEvent.click(
      container.querySelector(".pulse-trace-summary") as HTMLButtonElement,
    );

    // Assert
    expect(
      container.querySelector(".pulse-trace-body .attachment-card"),
    ).toBeTruthy();
    expect(
      container.querySelector(".pulse-trace-body .tool-card"),
    ).toBeNull();
  });

  it("pulse_output_row_carries_its_folded_trace_line", () => {
    // Arrange
    const output = {
      ...messages[1],
      id: "pulse:run-1:output",
      pulse: { run_id: "run-1", role: "output" as const, intention_id: "morning_review" },
    };

    // Act
    const { container } = render(
      <ChatTab
        channel="discord"
        readOnly
        entries={[
          { message: messages[0] },
          { message: output, pulseTrace: { intentionId: "morning_review", entries: [] } },
        ]}
      />,
    );

    // Assert
    const rows = container.querySelectorAll(".timeline-messages > *");
    expect(rows).toHaveLength(2);
    expect(rows[0].querySelector(".pulse-trace")).toBeNull();
    expect(rows[1].querySelector(".pulse-trace-name")?.textContent).toBe("morning_review");
  });

  it("renders_date_separators_without_shifting_timeline_row_indices", () => {
    // Arrange
    const day1: ChatMessage = {
      id: "d1-m1",
      sender_id: "user",
      sender_kind: "user",
      content: "first day",
      timestamp: "2026-07-03T10:00:00.000Z",
      message_kind: "message",
    };
    const day1Reply: ChatMessage = {
      id: "d1-m2",
      sender_id: "lyre",
      sender_kind: "assistant",
      content: "same day reply",
      timestamp: "2026-07-03T11:00:00.000Z",
      message_kind: "message",
    };
    const day2: ChatMessage = {
      id: "d2-m1",
      sender_id: "user",
      sender_kind: "user",
      content: "next day",
      timestamp: "2026-07-04T10:00:00.000Z",
      message_kind: "message",
    };

    // Act
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        entries={[{ message: day1 }, { message: day1Reply }, { message: day2 }]}
        jumpRequest={{ index: 2, seq: 1 }}
      />,
    );

    // Assert
    const rows = container.querySelectorAll(".timeline-messages > *");
    expect(rows).toHaveLength(3);
    expect(rows[0].querySelector(".timeline-date-separator")?.textContent).toBe("2026/07/03");
    expect(rows[1].querySelector(".timeline-date-separator")).toBeNull();
    expect(rows[2].querySelector(".timeline-date-separator")?.textContent).toBe("2026/07/04");
    expect(rows[2].classList.contains("search-highlight")).toBe(true);
  });

  it("groups_consecutive_tools_within_same_day_and_remaps_jump_index", () => {
    // Arrange
    const mkTool = (id: string, name: string, timestamp: string): ChatMessage => ({
      id,
      sender_id: "assistant",
      sender_kind: "assistant",
      content: JSON.stringify({ tool: name, status: "success", result: "ok", duration_ms: 10 }),
      timestamp,
      message_kind: "tool_call",
    });
    const entries = [
      { message: mkTool("t1", "read", "2026-07-03T10:00:00.000Z") },
      { message: mkTool("t2", "grep", "2026-07-03T10:00:01.000Z") },
      { message: mkTool("t3", "bash", "2026-07-04T10:00:00.000Z") },
      {
        message: {
          id: "after",
          sender_id: "lyre",
          sender_kind: "assistant" as const,
          content: "done",
          timestamp: "2026-07-04T10:00:05.000Z",
          message_kind: "message",
        },
      },
    ];

    // Act: jumpRequest targets original entry index 3 ("after"), which maps to
    // display row index 2 because t1 + t2 are grouped into one row.
    const { container } = render(
      <ChatTab
        channel="web"
        readOnly={false}
        entries={entries}
        jumpRequest={{ index: 3, seq: 1 }}
      />,
    );

    // Assert
    const rows = container.querySelectorAll(".timeline-messages > *");
    expect(rows).toHaveLength(3);
    expect(rows[0].querySelector(".tool-group")).toBeTruthy();
    expect(rows[1].querySelector(".tool-card")).toBeTruthy();
    expect(rows[1].querySelector(".timeline-date-separator")?.textContent).toBe("2026/07/04");
    expect(rows[2].classList.contains("search-highlight")).toBe(true);
  });
});

describe("ChatTab speech", () => {
  const spoken = (id: string, sender: string) => ({
    message: {
      id,
      sender_id: sender,
      sender_kind: "assistant" as const,
      content: `from ${sender}`,
      timestamp: "2026-01-01T12:00:00Z",
      message_kind: "message",
    },
  });

  afterEach(() => {
    cleanup();
    releaseSpeechAudio();
    vi.unstubAllGlobals();
  });

  it("offers_playback_by_the_voice_of_each_speaker_and_stops_on_session_change", async () => {
    // Arrange: two agents speak, only one has a voice.
    const requests = stubSpeechApi();
    const tab = (sessionKey: string) => (
      <ChatTab
        sessionKey={sessionKey}
        channel="web"
        readOnly={false}
        chatId={7}
        agentVoiceEnabled={{ lyre: true, ace: false }}
        entries={[spoken("m1", "lyre"), spoken("m2", "ace")]}
      />
    );
    const view = render(tab("chat:7"));
    const buttons = view.getAllByRole("button", { name: "Play response aloud" });
    expect(buttons).toHaveLength(1);
    fireEvent.click(buttons[0]);
    await waitFor(() => expect(requests).toHaveLength(1));
    expect(requests[0].url).toBe("/api/sessions/7/messages/m1/speech");

    // Act
    view.rerender(tab("chat:8"));

    // Assert
    expect(requests[0].signal.aborted).toBe(true);
  });
});
