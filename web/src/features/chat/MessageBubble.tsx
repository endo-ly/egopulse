import { memo } from "react";
import type { ChatMessage } from "../../shared/api/types";
import { useCopyButton } from "../../shared/hooks/useCopyButton";
import { Button } from "../../shared/ui/Button";
import { MarkdownRenderer } from "../../shared/ui/MarkdownRenderer";
import { MessageHeader } from "./MessageHeader";
import { PulseTrace } from "./PulseTrace";
import { SpeechButton } from "./SpeechButton";
import type { PulseTraceData } from "./timelineEntries";

export interface MessageBubbleProps {
  message: ChatMessage;
  /** False when an earlier row of the same turn already names the sender. */
  showHeader?: boolean;
  /** agent id → avatar object URL; assistant messages use it when present. */
  agentAvatars?: Record<string, string>;
  agentLabels?: Record<string, string>;
  /** Folded activation trace when this message is a delivered Pulse output. */
  pulseTrace?: PulseTraceData;
  /** Bearer token used for attachment blobs and speech requests. */
  authToken?: string;
  /** Numeric chat id of the session; unknown until the session is saved. */
  chatId?: number;
  /** Whether the agent that wrote this message has a voice. */
  voiceEnabled?: boolean;
}

export const MessageBubble = memo(function MessageBubble({
  message,
  showHeader = true,
  agentAvatars,
  agentLabels,
  pulseTrace,
  authToken,
  chatId,
  voiceEnabled = false,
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
  // A live entry (it still has its run) may not be saved yet, and the server
  // can only read saved messages.
  const speechChatId = showCopy && voiceEnabled && message.runId === undefined ? chatId : undefined;

  return (
    <div className={cls}>
      {showHeader && (
        <MessageHeader
          senderId={message.sender_id}
          senderKind={message.sender_kind}
          timestamp={message.timestamp}
          agentAvatars={agentAvatars}
          agentLabels={agentLabels}
        />
      )}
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
          <Button
            variant="ghost"
            size="sm"
            className="message-action-btn message-copy-btn"
            data-feedback={copyLabel !== "Copy" ? "true" : undefined}
            aria-label={copyLabel === "Copy" ? "Copy response" : copyLabel}
            onClick={() => copy(message.content)}
          >
            <CopyIcon />
            <span>{copyLabel}</span>
          </Button>
          {speechChatId !== undefined && (
            <SpeechButton chatId={speechChatId} messageId={message.id} authToken={authToken ?? ""} />
          )}
        </div>
      )}
    </div>
  );
});

function CopyIcon() {
  return (
    <svg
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
