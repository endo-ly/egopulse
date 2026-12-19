import { memo } from "react";
import type { ChatMessage } from "../../shared/api/types";
import { useCopyButton } from "../../shared/hooks/useCopyButton";
import { MarkdownRenderer } from "../../shared/ui/MarkdownRenderer";
import { MessageHeader } from "./MessageHeader";
import { PulseTrace } from "./PulseTrace";
import type { PulseTraceData } from "./timelineEntries";

export interface MessageBubbleProps {
  message: ChatMessage;
  /** agent id → avatar object URL; assistant messages use it when present. */
  agentAvatars?: Record<string, string>;
  /** Folded activation trace when this message is a delivered Pulse output. */
  pulseTrace?: PulseTraceData;
  /** Bearer token used to fetch attachment blobs in a folded trace. */
  authToken?: string;
}

export const MessageBubble = memo(function MessageBubble({
  message,
  agentAvatars,
  pulseTrace,
  authToken,
}: MessageBubbleProps) {
  const { copy, label: copyLabel } = useCopyButton();
  // A failed Turn is persisted as a transcript entry so it survives a reload;
  // it reads as an error rather than as a system notice.
  const isFailure = message.message_kind === "turn_failure";
  const cls = `message-row bubble-${isFailure ? "failure" : message.sender_kind}`;
  const showCopy =
    message.sender_kind === "assistant" &&
    !isFailure &&
    message.content.trim().length > 0;

  return (
    <div className={cls}>
      <MessageHeader
        senderId={message.sender_id}
        senderKind={message.sender_kind}
        timestamp={message.timestamp}
        agentAvatars={agentAvatars}
      />
      {pulseTrace && <PulseTrace trace={pulseTrace} authToken={authToken} />}
      <div className={isFailure ? "message-body run-error" : "message-body"}>
        {message.sender_kind === "assistant" ? (
          <MarkdownRenderer content={message.content} />
        ) : (
          <>{message.content}</>
        )}
      </div>
      {message.finish_reason === "max_output_tokens" && (
        <div className="message-truncation-notice" role="status">
          The response stopped at the output limit, so it may be incomplete.
        </div>
      )}
      {showCopy && (
        <div className="message-actions">
          <button
            type="button"
            className="message-copy-btn"
            data-feedback={copyLabel !== "Copy" ? "true" : undefined}
            aria-label={copyLabel === "Copy" ? "Copy response" : copyLabel}
            onClick={() => copy(message.content)}
          >
            <CopyIcon />
            <span>{copyLabel}</span>
          </button>
        </div>
      )}
    </div>
  );
});

function CopyIcon() {
  return (
    <svg
      width="13"
      height="13"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <rect x="9" y="9" width="13" height="13" rx="2" ry="2" />
      <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
    </svg>
  );
}
