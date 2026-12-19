import type { ChatMessage, ToolEventData } from "../../shared/api/types";
import { parseToolEvent, toolAttachments } from "./toolEvent";

export interface ToolCallItem {
  message: ChatMessage;
  event: ToolEventData;
}

export type GroupedRun<T> =
  | { kind: "single"; startIndex: number; endIndex: number; item: T }
  | { kind: "tool_group"; startIndex: number; endIndex: number; items: ToolCallItem[] };

/**
 * Groups runs of 2+ consecutive non-attachment tool rows into `tool_group`
 * entries. Callers can supply `canJoinGroup` to prevent crossing boundaries
 * such as local date separators.
 */
export function groupConsecutiveTools<T>(
  entries: readonly T[],
  getMessage: (entry: T) => ChatMessage,
  canJoinGroup?: (first: ChatMessage, next: ChatMessage) => boolean,
): GroupedRun<T>[] {
  const rows: GroupedRun<T>[] = [];
  let i = 0;
  while (i < entries.length) {
    const firstMessage = getMessage(entries[i]);
    const firstEvent = parseGroupableToolEvent(firstMessage);
    if (!firstEvent) {
      rows.push({ kind: "single", startIndex: i, endIndex: i, item: entries[i] });
      i += 1;
      continue;
    }
    const items: ToolCallItem[] = [{ message: firstMessage, event: firstEvent }];
    let j = i + 1;
    while (j < entries.length) {
      const nextMessage = getMessage(entries[j]);
      const nextEvent = parseGroupableToolEvent(nextMessage);
      if (!nextEvent) break;
      if (canJoinGroup && !canJoinGroup(firstMessage, nextMessage)) break;
      items.push({ message: nextMessage, event: nextEvent });
      j += 1;
    }
    if (items.length === 1) {
      rows.push({ kind: "single", startIndex: i, endIndex: i, item: entries[i] });
    } else {
      rows.push({ kind: "tool_group", startIndex: i, endIndex: j - 1, items });
    }
    i = j;
  }
  return rows;
}

function parseGroupableToolEvent(message: ChatMessage): ToolEventData | null {
  const event = parseToolEvent(message);
  if (!event) return null;
  if (toolAttachments(event).length > 0) return null;
  return event;
}

/** Summarizes tool counts in first-seen order (e.g. `bash ×2, grep, edit`). */
export function summarizeToolNames(items: readonly ToolCallItem[]): string {
  const counts = new Map<string, number>();
  for (const item of items) {
    counts.set(item.event.name, (counts.get(item.event.name) ?? 0) + 1);
  }
  return Array.from(counts.entries())
    .map(([name, count]) => (count > 1 ? `${name} ×${count}` : name))
    .join(", ");
}

/** Sums known tool durations, returning null when none are recorded. */
export function sumToolDurations(items: readonly ToolCallItem[]): number | null {
  let total = 0;
  let hasAny = false;
  for (const item of items) {
    if (typeof item.event.duration_ms === "number" && Number.isFinite(item.event.duration_ms)) {
      total += item.event.duration_ms;
      hasAny = true;
    }
  }
  return hasAny ? total : null;
}
