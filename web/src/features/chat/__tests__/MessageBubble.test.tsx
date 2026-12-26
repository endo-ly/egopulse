import { describe, it, expect, vi } from "vitest";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { MessageBubble } from "../MessageBubble";
import type { ChatMessage } from "../../../shared/api/types";

function msg(overrides: Partial<ChatMessage>): ChatMessage {
  return {
    id: "m1",
    sender_id: "lyre",
    sender_kind: "assistant",
    content: "hello",
    timestamp: "2026-01-01T12:00:00Z",
    message_kind: "message",
    ...overrides,
  };
}

describe("MessageBubble", () => {
  it("message_bubble_renders_per_sender_kind", () => {
    const kinds: Array<{ kind: string; cls: string }> = [
      { kind: "user", cls: "bubble-user" },
      { kind: "assistant", cls: "bubble-assistant" },
      { kind: "system", cls: "bubble-system" },
      { kind: "tool", cls: "bubble-tool" },
    ];

    for (const { kind, cls } of kinds) {
      const { container } = render(
        <MessageBubble message={msg({ sender_kind: kind as ChatMessage["sender_kind"] })} />,
      );
      const row = container.querySelector(`.${cls}`);
      expect(row).toBeTruthy();
      const header = row?.querySelector(".message-header");
      expect(header).toBeTruthy();
      const avatar = header?.querySelector(".avatar");
      // User messages render no avatar; all others do.
      expect(avatar !== null).toBe(kind !== "user");
      const time = header?.querySelector(".message-time");
      expect(time).toBeTruthy();
    }
  });

  it("turn_failure_renders_as_an_error_entry", () => {
    // Act
    const { container } = render(
      <MessageBubble
        message={msg({
          sender_kind: "system",
          message_kind: "turn_failure",
          content: "LLM API server error. Please try again later.",
        })}
      />,
    );

    // Assert: a failed Turn is a transcript entry, not a system notice.
    const row = container.querySelector(".bubble-failure");
    expect(row).toBeTruthy();
    expect(container.querySelector(".bubble-system")).toBeNull();
    expect(row?.querySelector(".message-body")?.classList.contains("run-error")).toBe(
      true,
    );
    expect(row?.querySelector(".message-body")?.textContent).toBe(
      "LLM API server error. Please try again later.",
    );
  });

  it("shows_an_output_limit_notice_only_for_truncated_answers", () => {
    // Arrange: one truncated answer and one complete answer.
    const truncated = render(
      <MessageBubble
        message={msg({ content: "partial", finish_reason: "max_output_tokens" })}
      />,
    );
    const complete = render(<MessageBubble message={msg({ content: "done" })} />);

    // Assert: only the truncated answer carries the notice.
    expect(
      truncated.container.querySelector(".message-truncation-notice")?.textContent,
    ).toContain("output limit");
    expect(complete.container.querySelector(".message-truncation-notice")).toBeNull();
  });

  it("assistant_message_renders_content_without_stream_markers", () => {
    // Message identity is stable, so bubbles carry no draft/cursor state:
    // progress is a separate indicator row owned by ChatTab.
    const { container } = render(
      <MessageBubble message={msg({ id: "turn:t1:assistant:1", content: "partial" })} />,
    );
    expect(container.querySelector(".streaming-cursor")).toBeNull();
    expect(container.querySelector(".thinking-dots")).toBeNull();
  });

  it("pulse_output_shows_only_the_intention_until_expanded", () => {
    // Arrange
    const pulse = { run_id: "run-1", intention_id: "morning_review" };
    const trace = {
      intentionId: "morning_review",
      entries: [
        msg({
          id: "pulse:run-1:input",
          sender_kind: "user",
          content: "Attention:\nCheck today's schedule.",
          message_kind: "system_event",
          pulse: { ...pulse, role: "input" as const },
        }),
        msg({
          id: "tool:call-1",
          content: JSON.stringify({ tool: "read", status: "success", result: "ok" }),
          message_kind: "tool_call",
          pulse: { ...pulse, role: "step" as const },
        }),
      ],
    };
    const { container } = render(
      <MessageBubble message={msg({ content: "おはようございます" })} pulseTrace={trace} />,
    );
    const summary = container.querySelector(".pulse-trace-summary") as HTMLButtonElement;

    // Assert: collapsed by default, naming the intention only.
    expect(summary.textContent).toBe("morning_review");
    expect(summary.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector(".pulse-trace-body")).toBeNull();

    // Act
    act(() => summary.click());

    // Assert: the trace opens in place.
    expect(summary.getAttribute("aria-expanded")).toBe("true");
    const body = container.querySelector(".pulse-trace-body");
    expect(body?.querySelector(".pulse-trace-input")?.textContent).toContain(
      "Check today's schedule.",
    );
    expect(body?.querySelector(".tool-card")).toBeTruthy();
  });

  it("ordinary_message_has_no_pulse_line", () => {
    // Act
    const { container } = render(<MessageBubble message={msg({})} />);

    // Assert
    expect(container.querySelector(".pulse-trace")).toBeNull();
  });

  it("assistant_message_goes_by_the_agents_display_name", () => {
    // Arrange / Act
    const { container } = render(
      <MessageBubble message={msg({ sender_id: "lyre" })} agentLabels={{ lyre: "Lyre" }} />,
    );

    // Assert
    expect(container.querySelector(".message-sender")?.textContent).toBe("Lyre");
  });

  it("assistant_avatar_uses_image_and_letter_fallback", () => {
    const withImage = render(
      <MessageBubble
        message={msg({ sender_id: "lyre" })}
        agentAvatars={{ lyre: "blob:lyre-avatar" }}
      />,
    );
    const imageAvatar = withImage.container.querySelector(".avatar");
    expect(imageAvatar?.querySelector("img")?.getAttribute("src")).toBe(
      "blob:lyre-avatar",
    );
    expect(imageAvatar?.textContent).toBe("");
    cleanup();

    const withoutImage = render(
      <MessageBubble message={msg({ sender_id: "lyre" })} agentAvatars={{}} />,
    );
    const letterAvatar = withoutImage.container.querySelector(".avatar");
    expect(letterAvatar?.querySelector("img")).toBeNull();
    expect(letterAvatar?.textContent).toBe("L");
  });

  it("assistant_message_shows_copy_button_and_copies_markdown", async () => {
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
        <MessageBubble message={msg({ sender_kind: "assistant", content: "# Title\n\nBody" })} />,
      );
      const userBubble = render(
        <MessageBubble message={msg({ sender_kind: "user", content: "hi" })} />,
      );
      const failureBubble = render(
        <MessageBubble
          message={msg({ sender_kind: "system", message_kind: "turn_failure", content: "err" })}
        />,
      );

      // Act
      const copyBtn = container.querySelector(".message-copy-btn") as HTMLButtonElement;
      fireEvent.click(copyBtn);
      await new Promise((r) => setTimeout(r, 0));

      // Assert
      expect(writeText).toHaveBeenCalledWith("# Title\n\nBody");
      expect(copyBtn.textContent).toContain("Copied");
      expect(copyBtn.getAttribute("aria-label")).toBe("Copied");
      expect(userBubble.container.querySelector(".message-copy-btn")).toBeNull();
      expect(failureBubble.container.querySelector(".message-copy-btn")).toBeNull();
    } finally {
      if (originalClipboard) {
        Object.defineProperty(navigator, "clipboard", originalClipboard);
      } else {
        delete (navigator as { clipboard?: unknown }).clipboard;
      }
    }
  });

  it.each([
    ["a_saved_answer_with_a_voice", {}, { chatId: 7, voiceEnabled: true }, true],
    ["an_agent_without_a_voice", {}, { chatId: 7, voiceEnabled: false }, false],
    ["an_unsaved_session", {}, { voiceEnabled: true }, false],
    ["a_streaming_or_unconfirmed_answer", { runId: "r1" }, { chatId: 7, voiceEnabled: true }, false],
    ["a_user_message", { sender_kind: "user" as const }, { chatId: 7, voiceEnabled: true }, false],
    [
      "a_turn_failure",
      { sender_kind: "system" as const, message_kind: "turn_failure" },
      { chatId: 7, voiceEnabled: true },
      false,
    ],
  ])("offers_playback_only_where_it_can_work: %s", (_name, message, props, offered) => {
    // Act
    const view = render(<MessageBubble message={msg(message)} {...props} />);

    // Assert
    expect(view.queryByRole("button", { name: "Play response aloud" }) !== null).toBe(offered);
    view.unmount();
  });
});
