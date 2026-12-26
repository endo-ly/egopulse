import { useState } from "react";
import { DisclosureChevron } from "../../shared/ui/DisclosureChevron";
import { Spinner } from "../../shared/ui/Spinner";
import { ToolCard } from "./ToolCard";
import { formatDuration, splitToolSummary } from "./toolFormat";
import {
  sumToolDurations,
  summarizeToolNames,
  type ToolCallItem,
} from "./toolGroup";
import { formatElapsed, useElapsedMs } from "./useElapsedMs";

export interface ToolGroupProps {
  items: ToolCallItem[];
  defaultExpanded?: boolean;
}

/**
 * Folds consecutive tool calls into one quiet row while keeping each call
 * individually expandable inside. Starts collapsed regardless of state.
 */
export function ToolGroup({ items, defaultExpanded = false }: ToolGroupProps) {
  const [expanded, setExpanded] = useState(defaultExpanded);

  let pendingCount = 0;
  let errorCount = 0;
  let uncertainCount = 0;
  let activePending: ToolCallItem | null = null;
  for (const item of items) {
    if (item.event.state === "pending") {
      pendingCount += 1;
      activePending = item;
    } else if (item.event.state === "error") {
      errorCount += 1;
    } else if (item.event.state === "uncertain") {
      uncertainCount += 1;
    }
  }

  const completedCount = items.length - pendingCount;
  const isRunning = pendingCount > 0;
  const elapsedMs = useElapsedMs(isRunning, activePending?.message.timestamp);
  const elapsedLabel = formatElapsed(elapsedMs);
  const namesSummary = summarizeToolNames(items);
  const totalDuration = sumToolDurations(items);
  const durationLabel = totalDuration != null ? formatDuration(totalDuration) : "";

  const activeParts = activePending
    ? splitToolSummary(activePending.event.name, activePending.event.input)
    : null;
  const pendingSuffix =
    pendingCount > 1
      ? `— running… (${completedCount}/${items.length} done)`
      : `— running… (${Math.min(items.length, completedCount + 1)}/${items.length})`;
  const fullSummary =
    isRunning && activeParts
      ? `${activeParts.full} ${pendingSuffix}`
      : `${items.length} tool calls · ${namesSummary}`;

  return (
    <div className="tool-group">
      <button
        type="button"
        className="tool-group-header"
        aria-expanded={expanded}
        onClick={() => setExpanded((open) => !open)}
      >
        <DisclosureChevron />
        <span className="tool-group-summary" title={fullSummary}>
          {isRunning && activeParts ? (
            <>
              <span className="tool-card-name">{activeParts.name}</span>
              {activeParts.args && (
                <>
                  {" "}
                  <span className="tool-card-args">{activeParts.args}</span>
                </>
              )}
              <span className="tool-card-args"> {pendingSuffix}</span>
            </>
          ) : (
            <>
              <span className="tool-card-name">{items.length} tool calls</span>
              <span aria-hidden="true">
                ·
              </span>
              <span className="tool-card-args">{namesSummary}</span>
            </>
          )}
        </span>
        <span className="tool-card-badge">
          {errorCount > 0 && (
            <span className="tool-card-error-badge">
              <span className="tool-card-status-dot" aria-hidden="true" />
              {errorCount} {errorCount === 1 ? "error" : "errors"}
            </span>
          )}
          {uncertainCount > 0 && (
            <span className="tool-card-uncertain-badge">
              <span className="tool-card-status-dot" aria-hidden="true" />
              {uncertainCount} interrupted
            </span>
          )}
          {isRunning ? (
            <>
              {elapsedLabel && (
                <span className="tool-card-duration">{elapsedLabel}</span>
              )}
              <Spinner size="sm" />
            </>
          ) : (
            durationLabel && (
              <span className="tool-card-duration">{durationLabel}</span>
            )
          )}
        </span>
      </button>
      {expanded && (
        <div className="tool-group-body">
          {items.map((item) => (
            <ToolCard
              key={item.message.id}
              event={item.event}
              startedAt={item.message.timestamp}
            />
          ))}
        </div>
      )}
    </div>
  );
}
