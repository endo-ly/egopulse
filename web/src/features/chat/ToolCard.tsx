import { useState } from "react";
import { useCopyButton } from "../../shared/hooks/useCopyButton";
import { DiffViewer } from "../../shared/ui/DiffViewer";
import { Spinner } from "../../shared/ui/Spinner";
import type { ToolEventData } from "../../shared/api/types";
import {
  extractBashCommand,
  extractEditBlocks,
  extractWriteContent,
  formatDuration,
  splitToolSummary,
  toolCategory,
  type ToolCategory,
} from "./toolFormat";
import { formatElapsed, useElapsedMs } from "./useElapsedMs";

export interface ToolCardProps {
  event: ToolEventData;
  defaultExpanded?: boolean;
  /** Timestamp when the call entered pending state (used for live elapsed time). */
  startedAt?: string;
}

export function ToolCard({ event, defaultExpanded, startedAt }: ToolCardProps) {
  const [expanded, setExpanded] = useState(defaultExpanded === true);
  const elapsedMs = useElapsedMs(event.state === "pending", startedAt);
  const elapsedLabel = formatElapsed(elapsedMs);

  const parts = splitToolSummary(event.name, event.input);
  const fullSummary = event.state === "pending" ? `${parts.full} — running…` : parts.full;
  const category = toolCategory(event.name);
  const durationLabel =
    event.duration_ms != null ? formatDuration(event.duration_ms) : "";
  const stateCls = `tool-card tool-card-${event.state}`;
  const outputText = typeof event.output === "string" ? event.output : "";
  const hasOutput = outputText.trim().length > 0;
  const outputLabel =
    event.state === "error"
      ? event.error_kind
        ? `Error · ${event.error_kind}`
        : "Error"
      : event.state === "uncertain"
        ? "Status"
        : "Output";

  return (
    <div className={stateCls}>
      <button
        type="button"
        className="tool-card-header"
        aria-expanded={expanded}
        onClick={() => setExpanded((e) => !e)}
      >
        <ToolChevronIcon />
        <span className="tool-card-icon" aria-hidden="true">
          <CategoryIcon category={category} />
        </span>
        <span className="tool-card-summary" title={fullSummary}>
          <span className="tool-card-name">{parts.name}</span>
          {parts.args && (
            <>
              {" "}
              <span className="tool-card-args">{parts.args}</span>
            </>
          )}
          {event.state === "pending" && (
            <span className="tool-card-args"> — running…</span>
          )}
        </span>
        <span className="tool-card-badge">
          {event.state === "pending" && (
            <>
              {elapsedLabel && (
                <span className="tool-card-duration">{elapsedLabel}</span>
              )}
              <Spinner size="sm" />
            </>
          )}
          {event.state === "success" && durationLabel && (
            <span className="tool-card-duration">{durationLabel}</span>
          )}
          {event.state === "error" && (
            <span className="tool-card-error-badge">
              <span className="tool-card-status-dot" aria-hidden="true" />
              error
            </span>
          )}
          {event.state === "uncertain" && (
            <span className="tool-card-uncertain-badge">
              <span className="tool-card-status-dot" aria-hidden="true" />
              interrupted
            </span>
          )}
        </span>
      </button>
      {expanded && (
        <div className="tool-card-body">
          <ToolInputSection event={event} />
          {hasOutput && (
            <ToolOutputSection label={outputLabel} text={outputText} />
          )}
        </div>
      )}
    </div>
  );
}

function ToolInputSection({ event }: { event: ToolEventData }) {
  const editData = extractEditBlocks(event.name, event.input);
  if (editData) {
    return (
      <div className="tool-card-section">
        <div className="tool-card-section-header">
          <span className="tool-card-section-label">
            Diff ({editData.edits.length}{" "}
            {editData.edits.length === 1 ? "edit" : "edits"})
          </span>
        </div>
        <div className="tool-card-diffs">
          {editData.edits.map((edit, idx) => (
            <div key={idx} className="tool-card-diff-item">
              {editData.edits.length > 1 && (
                <span className="tool-card-diff-index">Edit #{idx + 1}</span>
              )}
              <DiffViewer
                before={edit.oldText}
                after={edit.newText}
                fileName={editData.path}
              />
            </div>
          ))}
        </div>
      </div>
    );
  }

  const command = extractBashCommand(event.name, event.input);
  if (command != null) {
    return (
      <ToolCodeSection label="Command" text={command} copyable />
    );
  }

  const writeData = extractWriteContent(event.name, event.input);
  if (writeData) {
    return (
      <ToolCodeSection label="Content" text={writeData.content} copyable />
    );
  }

  if (event.input != null) {
    return (
      <ToolCodeSection
        label="Input"
        text={JSON.stringify(event.input, null, 2)}
      />
    );
  }

  return null;
}

function ToolOutputSection({ label, text }: { label: string; text: string }) {
  return <ToolCodeSection label={label} text={text} copyable />;
}

function ToolCodeSection({
  label,
  text,
  copyable = false,
}: {
  label: string;
  text: string;
  copyable?: boolean;
}) {
  const { copy, label: copyLabel } = useCopyButton();

  return (
    <div className="tool-card-section">
      <div className="tool-card-section-header">
        <span className="tool-card-section-label">{label}</span>
        {copyable && (
          <button
            type="button"
            className="code-block-copy"
            onClick={() => copy(text)}
          >
            {copyLabel}
          </button>
        )}
      </div>
      <pre className="tool-card-io">
        <code>{text}</code>
      </pre>
    </div>
  );
}

export function ToolChevronIcon() {
  return (
    <svg
      className="tool-card-chevron"
      width="12"
      height="12"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2.25"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="m9 18 6-6-6-6" />
    </svg>
  );
}

function CategoryIcon({ category }: { category: ToolCategory }) {
  switch (category) {
    case "file":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
          <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8Z" />
          <polyline points="14 2 14 8 20 8" />
        </svg>
      );
    case "terminal":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
          <polyline points="4 17 10 11 4 5" />
          <line x1="12" y1="19" x2="20" y2="19" />
        </svg>
      );
    case "search":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
          <circle cx="11" cy="11" r="8" />
          <path d="m21 21-4.3-4.3" />
        </svg>
      );
    case "send":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
          <line x1="22" y1="2" x2="11" y2="13" />
          <polygon points="22 2 15 22 11 13 2 9 22 2" />
        </svg>
      );
    case "pulse":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
          <path d="M22 12h-4l-3 9L9 3l-3 9H2" />
        </svg>
      );
    case "skill":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
          <path d="m12 3-1.9 5.8a2 2 0 0 1-1.3 1.3L3 12l5.8 1.9a2 2 0 0 1 1.3 1.3L12 21l1.9-5.8a2 2 0 0 1 1.3-1.3L21 12l-5.8-1.9a2 2 0 0 1-1.3-1.3Z" />
        </svg>
      );
    case "tool":
      return (
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
          <path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z" />
        </svg>
      );
  }
}
