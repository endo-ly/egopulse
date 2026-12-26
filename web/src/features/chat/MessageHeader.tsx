import type { ChatMessage } from "../../shared/api/types";
import { AgentAvatar } from "../../shared/ui/AgentAvatar";

interface MessageHeaderProps {
  senderId: string;
  senderKind: ChatMessage["sender_kind"];
  timestamp?: string;
  /** agent id → avatar object URL; assistant rows use it when present. */
  agentAvatars?: Record<string, string>;
  /** agent id → display name; anyone else goes by their sender id. */
  agentLabels?: Record<string, string>;
}

function formatTimestamp(ts: string): string {
  const d = new Date(ts);
  const now = new Date();
  const sameDay = d.toDateString() === now.toDateString();
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  if (sameDay) return `${hh}:${mm}`;
  const mo = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  return `${mo}/${dd} ${hh}:${mm}`;
}

/** Avatar, sender label, and optional timestamp shared by every timeline row. */
export function MessageHeader({
  senderId,
  senderKind,
  timestamp,
  agentAvatars,
  agentLabels,
}: MessageHeaderProps) {
  const avatarSrc =
    senderKind === "assistant" ? agentAvatars?.[senderId] : undefined;
  const name = senderKind === "user" ? "You" : (agentLabels?.[senderId] ?? senderId);

  return (
    <div className="message-header">
      {senderKind !== "user" && (
        <AgentAvatar name={name} url={avatarSrc} size="md" />
      )}
      <span className="message-sender">{name}</span>
      {timestamp && (
        <span className="message-time" title={timestamp}>
          {formatTimestamp(timestamp)}
        </span>
      )}
    </div>
  );
}
