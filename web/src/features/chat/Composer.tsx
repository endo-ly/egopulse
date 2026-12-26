import {
  useState,
  useRef,
  useEffect,
  useLayoutEffect,
  type KeyboardEvent,
} from "react";
import { loadDraft, saveDraft } from "./draftStorage";
import { matchSlashCommands } from "./slashCommands";
import { IconButton } from "../../shared/ui/Button";
import { randomId } from "../../shared/lib/random";

export interface ComposerProps {
  /** Resolves true when the send was accepted; the text is kept otherwise. */
  onSubmit: (text: string, draftId: string) => Promise<boolean>;
  disabled?: boolean;
  storageKey?: string;
}

export function Composer({ onSubmit, disabled, storageKey }: ComposerProps) {
  const [text, setText] = useState(() => loadDraft(storageKey));
  const [suggestIndex, setSuggestIndex] = useState(-1);
  const [suggestHidden, setSuggestHidden] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const submittingRef = useRef(false);
  const submitVersionRef = useRef(0);
  const storageKeyRef = useRef(storageKey);
  const loadedStorageKeyRef = useRef(storageKey);
  const draftVersionRef = useRef(0);
  const draftIdRef = useRef(randomId());

  if (storageKeyRef.current !== storageKey) {
    storageKeyRef.current = storageKey;
    draftVersionRef.current += 1;
    draftIdRef.current = randomId();
  }

  const matches = matchSlashCommands(text);
  const showSuggestPopup =
    text.startsWith("/") && matches.length > 0 && !suggestHidden;

  // Load the new session's draft before paint so the previous session's text
  // and slash suggestions never flash in the composer.
  useLayoutEffect(() => {
    if (loadedStorageKeyRef.current === storageKey) return;
    loadedStorageKeyRef.current = storageKey;
    setText(loadDraft(storageKey));
    setSuggestIndex(-1);
    setSuggestHidden(false);
    // The previous session's ack may still arrive; it must not clear this
    // session's submit state when it does.
    submitVersionRef.current += 1;
    submittingRef.current = false;
    setSubmitting(false);
  }, [storageKey]);

  useEffect(() => {
    saveDraft(storageKey, text);
  }, [text, storageKey]);

  // Auto-grow the textarea with its content (up to the CSS max-height,
  // beyond which it scrolls internally).
  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${el.scrollHeight}px`;
  }, [text]);

  const submit = () => {
    const trimmed = text.trim();
    if (!trimmed || disabled || submittingRef.current) return;
    const keyAtSubmit = storageKey;
    const draftVersionAtSubmit = draftVersionRef.current;
    const draftIdAtSubmit = draftIdRef.current;
    const submitVersion = ++submitVersionRef.current;
    submittingRef.current = true;
    setSubmitting(true);
    void (async () => {
      try {
        const accepted = await onSubmit(trimmed, draftIdAtSubmit);
        if (!accepted) return;
        // The user may have switched sessions or changed the draft while
        // the ack was in flight; never clear a newer draft.
        if (
          storageKeyRef.current !== keyAtSubmit ||
          draftVersionRef.current !== draftVersionAtSubmit
        ) {
          return;
        }
        setText("");
        draftIdRef.current = randomId();
        draftVersionRef.current += 1;
        setSuggestIndex(-1);
        setSuggestHidden(false);
      } finally {
        if (submitVersionRef.current === submitVersion) {
          submittingRef.current = false;
          setSubmitting(false);
        }
      }
    })();
  };

  const acceptSuggestion = (index: number) => {
    draftVersionRef.current += 1;
    draftIdRef.current = randomId();
    setText(matches[index].name + " ");
    setSuggestIndex(-1);
    setSuggestHidden(false);
    textareaRef.current?.focus();
  };

  const handleKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (showSuggestPopup) {
      if (e.key === "ArrowDown") {
        e.preventDefault();
        setSuggestIndex((i) => (i + 1) % matches.length);
        return;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        setSuggestIndex((i) => (i <= 0 ? matches.length - 1 : i - 1));
        return;
      }
      if (e.key === "Tab" || (e.key === "Enter" && suggestIndex >= 0)) {
        e.preventDefault();
        acceptSuggestion(suggestIndex >= 0 ? suggestIndex : 0);
        return;
      }
      // Escape dismisses the suggestion popup but keeps the typed text.
      if (e.key === "Escape") {
        e.preventDefault();
        setSuggestIndex(-1);
        setSuggestHidden(true);
        return;
      }
    }

    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      submit();
    }
  };

  return (
    <div className="input-group composer-input-wrapper">
      {showSuggestPopup && (
        <ul className="command-suggest" role="listbox">
          {matches.map((cmd, i) => (
            <li
              key={cmd.name}
              className={`suggest-item ${i === suggestIndex ? "selected" : ""}`}
              role="option"
              aria-selected={i === suggestIndex}
              onClick={() => acceptSuggestion(i)}
            >
              <span className="suggest-name">{cmd.name}</span>
              <span className="suggest-desc">{cmd.description}</span>
            </li>
          ))}
        </ul>
      )}
      <textarea
        ref={textareaRef}
        className="input-bare composer-textarea"
        value={text}
        placeholder="Type a message…"
        disabled={disabled || submitting}
        onChange={(e) => {
          draftVersionRef.current += 1;
          draftIdRef.current = randomId();
          setText(e.target.value);
          setSuggestIndex(-1);
          setSuggestHidden(false);
        }}
        onKeyDown={handleKeyDown}
        rows={1}
      />
      <IconButton
        size="md"
        className="btn-primary composer-send"
        disabled={disabled || submitting || !text.trim()}
        onClick={submit}
        aria-label="Send message"
        title="Send message"
      >
        <svg
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="2.5"
          strokeLinecap="round"
          strokeLinejoin="round"
          aria-hidden="true"
        >
          <line x1="12" y1="19" x2="12" y2="5" />
          <polyline points="5 12 12 5 19 12" />
        </svg>
      </IconButton>
    </div>
  );
}
