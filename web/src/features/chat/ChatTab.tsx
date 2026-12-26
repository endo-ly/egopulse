import { Timeline } from "./Timeline";
import { MessageBubble } from "./MessageBubble";
import { MessageHeader } from "./MessageHeader";
import { ToolCard } from "./ToolCard";
import { ToolGroup } from "./ToolGroup";
import { AttachmentCard } from "./AttachmentCard";
import { Composer } from "./Composer";
import { ReadOnlyBanner } from "./ReadOnlyBanner";
import { Button } from "../../shared/ui/Button";
import { Spinner } from "../../shared/ui/Spinner";
import { parseToolEvent, toolAttachments, toolCaption } from "./toolEvent";
import { groupConsecutiveTools } from "./toolGroup";
import { stopSpeech } from "./useMessageSpeech";
import { useEffect, type JSX } from "react";
import type { TimelineEntry } from "./timelineEntries";

export interface ChatTabProps {
  channel: string;
  readOnly: boolean;
  /** Session the timeline belongs to; changing it resets scroll position. */
  sessionKey?: string;
  /** The agent that owns the session, used by progress and tool rows. */
  agentId?: string;
  /** Top-level timeline rows, with Pulse traces folded under their outputs. */
  entries?: TimelineEntry[];
  onSend?: (text: string, draftId: string) => Promise<boolean>;
  storageKey?: string;
  /** Jump request from the command palette: scroll to and flash the message. */
  jumpRequest?: { index: number; seq: number };
  /** agent id → avatar object URL; absent entries fall back to the letter. */
  agentAvatars?: Record<string, string>;
  /** agent id → display name. */
  agentLabels?: Record<string, string>;
  /** Assistant progress as UI state: rendered as a typing indicator row. */
  waitingForAssistant?: boolean;
  /** Loads the next older history page. */
  onLoadOlder?: () => void;
  /** Retries a failed older-page request. */
  onRetryOlder?: () => void;
  loadingOlder?: boolean;
  olderError?: string | null;
  /** True once the loaded history reaches the first committed message. */
  atHistoryStart?: boolean;
  /** Bumped after older messages are prepended. */
  olderLoadSeq?: number;
  /** Bearer token used to fetch attachment blobs. */
  authToken?: string;
  /** Numeric chat id of the session; unknown until the session is saved. */
  chatId?: number;
  /** agent id → whether its messages can be read aloud. */
  agentVoiceEnabled?: Record<string, boolean>;
}

/**
 * A progress or tool row belongs to the assistant's turn. When the preceding
 * row is already assistant-side, that row carries the turn's header.
 */
function startsAssistantTurn(entries: TimelineEntry[], index: number): boolean {
  if (index === 0) return true;
  const previous = entries[index - 1].message;
  return previous.sender_kind !== "assistant" && previous.sender_kind !== "tool";
}

/** A reply that follows a tool row of the same run belongs to a turn already introduced above it. */
function continuesTurn(entries: TimelineEntry[], index: number): boolean {
  if (index === 0) return false;
  const current = entries[index].message;
  const previous = entries[index - 1].message;
  return (
    current.sender_kind === "assistant" &&
    parseToolEvent(previous) !== null &&
    (previous.pulse?.run_id ?? null) === (current.pulse?.run_id ?? null)
  );
}

function localDateKey(timestamp: string | undefined): string | null {
  if (!timestamp) return null;
  const d = new Date(timestamp);
  if (Number.isNaN(d.getTime())) return null;
  return `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
}

function formatDateSeparator(timestamp: string, now = new Date()): string {
  const d = new Date(timestamp);
  const startOfDay = (date: Date) =>
    new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
  const diffDays = Math.round((startOfDay(now) - startOfDay(d)) / 86_400_000);
  if (diffDays === 0) return "Today";
  if (diffDays === 1) return "Yesterday";
  const yyyy = String(d.getFullYear());
  const mm = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  return `${yyyy}/${mm}/${dd}`;
}

export function ChatTab({
  channel,
  readOnly,
  sessionKey,
  agentId,
  entries = [],
  onSend,
  storageKey,
  jumpRequest,
  agentAvatars,
  agentLabels,
  waitingForAssistant = false,
  onLoadOlder,
  onRetryOlder,
  loadingOlder = false,
  olderError = null,
  atHistoryStart = false,
  olderLoadSeq = 0,
  authToken = "",
  chatId,
  agentVoiceEnabled,
}: ChatTabProps) {
  // Playback belongs to the transcript on screen.
  useEffect(() => stopSpeech, [sessionKey]);
  const waitingStartsTurn = startsAssistantTurn(entries, entries.length);
  const displayRows = groupConsecutiveTools(
    entries,
    (entry) => entry.message,
    (first, next) => localDateKey(first.timestamp) === localDateKey(next.timestamp),
  );
  const mappedJumpRequest = (() => {
    if (!jumpRequest) return undefined;
    const displayIndex = displayRows.findIndex(
      (row) => jumpRequest.index >= row.startIndex && jumpRequest.index <= row.endIndex,
    );
    return displayIndex >= 0
      ? { index: displayIndex, seq: jumpRequest.seq }
      : jumpRequest;
  })();

  return (
    <div className="chat-tab">
      <div className="timeline-stage">
        <Timeline
          sessionKey={sessionKey}
          jumpRequest={mappedJumpRequest}
          onReachTop={onLoadOlder}
          atHistoryStart={atHistoryStart}
          prependSeq={olderLoadSeq}
        >
          {displayRows.map((row) => {
            const firstMessage =
              row.kind === "single" ? row.item.message : row.items[0].message;
            const currentDateKey = localDateKey(firstMessage.timestamp);
            const prevDateKey =
              row.startIndex > 0
                ? localDateKey(entries[row.startIndex - 1].message.timestamp)
                : null;
            const dateLabel =
              currentDateKey && currentDateKey !== prevDateKey
                ? formatDateSeparator(firstMessage.timestamp)
                : null;

            const wrapWithDate = (key: string, node: JSX.Element) =>
              dateLabel ? (
                <div key={key} className="timeline-day-entry">
                  <div className="timeline-date-separator" role="separator" aria-label={dateLabel}>
                    <span>{dateLabel}</span>
                  </div>
                  {node}
                </div>
              ) : (
                node
              );

            if (row.kind === "tool_group") {
              const key = `tool-group:${row.items[0].message.id}`;
              return wrapWithDate(
                key,
                <div key={dateLabel ? undefined : key} className="message-row bubble-tool">
                  {agentId && startsAssistantTurn(entries, row.startIndex) && (
                    <MessageHeader
                      senderId={agentId}
                      senderKind="assistant"
                      timestamp={firstMessage.timestamp}
                      agentAvatars={agentAvatars}
                      agentLabels={agentLabels}
                    />
                  )}
                  <ToolGroup items={row.items} />
                </div>,
              );
            }

            const { message: m, pulseTrace } = row.item;
            const toolEvent = parseToolEvent(m);
            if (toolEvent) {
              const attachments = toolAttachments(toolEvent);
              if (attachments.length > 0) {
                const caption = toolCaption(toolEvent);
                return wrapWithDate(
                  m.id,
                  <div key={dateLabel ? undefined : m.id} className="message-row bubble-tool">
                    {agentId && startsAssistantTurn(entries, row.startIndex) && (
                      <MessageHeader
                        senderId={agentId}
                        senderKind="assistant"
                        timestamp={m.timestamp}
                        agentAvatars={agentAvatars}
                        agentLabels={agentLabels}
                      />
                    )}
                    {attachments.map((attachment) => (
                      <AttachmentCard
                        key={`${m.id}:${attachment.id}`}
                        attachment={attachment}
                        caption={caption}
                        authToken={authToken}
                      />
                    ))}
                  </div>,
                );
              }
              return wrapWithDate(
                m.id,
                <div key={dateLabel ? undefined : m.id} className="message-row bubble-tool">
                  {agentId && startsAssistantTurn(entries, row.startIndex) && (
                    <MessageHeader
                      senderId={agentId}
                      senderKind="assistant"
                      timestamp={m.timestamp}
                      agentAvatars={agentAvatars}
                      agentLabels={agentLabels}
                    />
                  )}
                  <ToolCard event={toolEvent} startedAt={m.timestamp} />
                </div>,
              );
            }
            return wrapWithDate(
              m.id,
              <MessageBubble
                key={dateLabel ? undefined : m.id}
                message={m}
                showHeader={!continuesTurn(entries, row.startIndex)}
                agentAvatars={agentAvatars}
                agentLabels={agentLabels}
                pulseTrace={pulseTrace}
                authToken={authToken}
                chatId={chatId}
                voiceEnabled={agentVoiceEnabled?.[m.sender_id] === true}
              />,
            );
          })}
          {waitingForAssistant && (
            <div className="message-row bubble-assistant">
              {agentId && waitingStartsTurn && (
                <MessageHeader
                  senderId={agentId}
                  senderKind="assistant"
                  agentAvatars={agentAvatars}
                  agentLabels={agentLabels}
                />
              )}
              <div className="message-body">
                <span className="thinking-dots" aria-label="assistant is responding">
                  <span />
                  <span />
                  <span />
                </span>
              </div>
            </div>
          )}
        </Timeline>
        {loadingOlder && (
          <div className="timeline-older-loading" role="status" aria-live="polite">
            <Spinner size="sm" />
            <span>Loading earlier messages…</span>
          </div>
        )}
        {olderError && !loadingOlder && (
          <div className="timeline-older-error" role="alert">
            <span>{olderError}</span>
            {onRetryOlder && (
              <Button size="sm" onClick={onRetryOlder}>
                Retry
              </Button>
            )}
          </div>
        )}
      </div>
      <div className="composer">
        {readOnly ? (
          <ReadOnlyBanner channel={channel} />
        ) : (
          <Composer
            onSubmit={onSend ?? (() => Promise.resolve(true))}
            storageKey={storageKey}
          />
        )}
      </div>
    </div>
  );
}
