import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent } from "react";

import type { PromptFileScope } from "../../shared/api/types";
import { countLineChanges } from "../../shared/lib/diff";
import { setUnsavedChanges } from "../../shared/lib/unsaved";
import { Button } from "../../shared/ui/Button";
import { DiffViewer } from "../../shared/ui/DiffViewer";
import { MarkdownRenderer } from "../../shared/ui/MarkdownRenderer";

export interface PromptFileEditorProps {
  /** Unique per layer, for the unsaved-changes guard. */
  formId: string;
  /** Trimmed content shown when editing started. */
  original: string;
  scope: PromptFileScope;
  saving: boolean;
  conflict: boolean;
  /** A non-conflict failure, e.g. a network error. */
  error: string | null;
  onSave: (content: string) => void;
  onCancel: () => void;
  onReload: () => void;
}

const INDENT = "  ";

function applyIndent(
  value: string,
  selectionStart: number,
  selectionEnd: number,
  outdent: boolean,
): { value: string; start: number; end: number } {
  if (!outdent && selectionStart === selectionEnd) {
    return {
      value: value.slice(0, selectionStart) + INDENT + value.slice(selectionEnd),
      start: selectionStart + INDENT.length,
      end: selectionStart + INDENT.length,
    };
  }

  const lineStart = value.lastIndexOf("\n", Math.max(0, selectionStart - 1)) + 1;
  const effectiveEnd =
    selectionEnd > selectionStart && value[selectionEnd - 1] === "\n" ? selectionEnd - 1 : selectionEnd;
  const lineEndIndex = value.indexOf("\n", effectiveEnd);
  const blockEnd = lineEndIndex === -1 ? value.length : lineEndIndex;
  const lines = value.slice(lineStart, blockEnd).split("\n");

  let removedFirst = 0;
  let deltaTotal = 0;
  const updated = lines.map((line, index) => {
    if (!outdent) {
      deltaTotal += INDENT.length;
      return INDENT + line;
    }
    const removed = line.startsWith(INDENT)
      ? INDENT.length
      : line.startsWith("\t") || line.startsWith(" ")
        ? 1
        : 0;
    if (index === 0) removedFirst = removed;
    deltaTotal -= removed;
    return line.slice(removed);
  });

  const nextStart = outdent
    ? Math.max(lineStart, selectionStart - removedFirst)
    : selectionStart + INDENT.length;
  const nextEnd = Math.max(nextStart, selectionEnd + deltaTotal);
  return {
    value: value.slice(0, lineStart) + updated.join("\n") + value.slice(blockEnd),
    start: nextStart,
    end: nextEnd,
  };
}

/** Inline Markdown editor with live preview, keyboard editing, and a before-save diff. */
export function PromptFileEditor({
  formId,
  original,
  scope,
  saving,
  conflict,
  error,
  onSave,
  onCancel,
  onReload,
}: PromptFileEditorProps) {
  const [draft, setDraft] = useState(original);
  const [mode, setMode] = useState<"write" | "preview">("write");
  // The diff is expensive for large files, so it is computed only while the
  // user has the Changes panel open.
  const [diffOpen, setDiffOpen] = useState(false);
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const pendingSelectionRef = useRef<{ start: number; end: number } | null>(null);

  const trimmedDraft = draft.trim();
  const trimmedOriginal = original.trim();
  const dirty = trimmedDraft !== trimmedOriginal;
  const clearsFile = trimmedOriginal !== "" && trimmedDraft === "";
  const canSave = dirty && !conflict && !saving;

  const counts = useMemo(
    () => (diffOpen ? countLineChanges(trimmedOriginal, trimmedDraft) : null),
    [diffOpen, trimmedOriginal, trimmedDraft],
  );

  useEffect(() => {
    setUnsavedChanges(formId, dirty);
    return () => setUnsavedChanges(formId, false);
  }, [formId, dirty]);

  const syncTextareaHeight = useCallback(() => {
    const el = textareaRef.current;
    if (!el || el.scrollHeight === 0) return;
    const scroller = el.closest(".agent-panel-body");
    const prevScrollTop = scroller ? scroller.scrollTop : null;
    el.style.height = "auto";
    const border = el.offsetHeight - el.clientHeight;
    el.style.height = `${el.scrollHeight + border}px`;
    if (scroller && prevScrollTop !== null && scroller.scrollTop !== prevScrollTop) {
      scroller.scrollTop = prevScrollTop;
    }
  }, []);

  useLayoutEffect(() => {
    if (mode !== "write") return;
    syncTextareaHeight();
  }, [draft, mode, syncTextareaHeight]);

  useEffect(() => {
    if (mode !== "write") return;
    globalThis.addEventListener("resize", syncTextareaHeight);
    return () => globalThis.removeEventListener("resize", syncTextareaHeight);
  }, [mode, syncTextareaHeight]);

  useEffect(() => {
    const pending = pendingSelectionRef.current;
    if (!pending || !textareaRef.current) return;
    textareaRef.current.setSelectionRange(pending.start, pending.end);
    pendingSelectionRef.current = null;
  }, [draft]);

  const handleEditorKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "s") {
      event.preventDefault();
      if (canSave) onSave(draft);
    }
  };

  const handleTextareaKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === "Tab") {
      event.preventDefault();
      const target = event.currentTarget;
      const next = applyIndent(target.value, target.selectionStart, target.selectionEnd, event.shiftKey);
      if (next.value === target.value) return;
      pendingSelectionRef.current = { start: next.start, end: next.end };
      setDraft(next.value);
    }
  };

  return (
    <div className="doc-card-editor" onKeyDown={handleEditorKeyDown}>
      {scope === "global" && (
        <p className="doc-card-editor-note">
          This is a shared global file. Saving it can affect other agents.
        </p>
      )}

      <div className="doc-card-editor-tabs" role="group" aria-label="Editor mode">
        <button
          type="button"
          className="doc-card-action"
          aria-pressed={mode === "write"}
          onClick={() => setMode("write")}
        >
          Write
        </button>
        <button
          type="button"
          className="doc-card-action"
          aria-pressed={mode === "preview"}
          onClick={() => setMode("preview")}
        >
          Preview
        </button>
      </div>

      {mode === "write" ? (
        <textarea
          ref={textareaRef}
          className="doc-card-editor-textarea"
          aria-label="Content"
          value={draft}
          onChange={(event) => setDraft(event.target.value)}
          onKeyDown={handleTextareaKeyDown}
          spellCheck={false}
        />
      ) : (
        <div className="doc-card-content doc-card-editor-preview">
          {trimmedDraft === "" ? (
            <p className="doc-card-empty">Nothing to preview.</p>
          ) : (
            <MarkdownRenderer content={draft} />
          )}
        </div>
      )}

      {clearsFile && (
        <p className="doc-card-editor-note">
          Saving an empty file disables this layer.
        </p>
      )}

      {dirty && (
        <div className="doc-card-editor-diff">
          <button
            type="button"
            className="doc-card-editor-diff-toggle"
            aria-expanded={diffOpen}
            onClick={() => setDiffOpen((open) => !open)}
          >
            Changes
            {counts && (
              <span className="tab-switch-count">
                <span className="count-add">+{counts.add}</span>{" "}
                <span className="count-remove">−{counts.remove}</span>
              </span>
            )}
          </button>
          {diffOpen && <DiffViewer before={trimmedOriginal} after={trimmedDraft} fileName="this file" />}
        </div>
      )}

      {conflict && (
        <p className="doc-card-editor-error" role="alert">
          This file changed elsewhere. Reload the latest content before saving again.
        </p>
      )}
      {error && (
        <p className="doc-card-editor-error" role="alert">
          {error}
        </p>
      )}

      <div className="doc-card-editor-actions">
        <span className="doc-card-editor-hint">Tab to indent · Cmd/Ctrl+S to save</span>
        {conflict && (
          <Button variant="secondary" onClick={onReload}>
            Reload
          </Button>
        )}
        <Button variant="secondary" onClick={onCancel} disabled={saving}>
          Cancel
        </Button>
        <Button
          variant="primary"
          busy={saving}
          disabled={!dirty || conflict}
          onClick={() => onSave(draft)}
        >
          Save
        </Button>
      </div>
    </div>
  );
}
