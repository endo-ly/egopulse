import { useEffect, useRef, useState } from "react";
import { copyText } from "../lib/clipboard";

type CopyState = "idle" | "copied" | "failed";

/** Tracks transient clipboard feedback and clears pending timers on unmount. */
export function useCopyButton() {
  const [copyState, setCopyState] = useState<CopyState>("idle");
  const resetTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (resetTimerRef.current !== null) {
        clearTimeout(resetTimerRef.current);
        resetTimerRef.current = null;
      }
    };
  }, []);

  const copy = (text: string) => {
    void copyText(text).then((copied) => {
      if (!mountedRef.current) return;
      if (resetTimerRef.current !== null) {
        clearTimeout(resetTimerRef.current);
      }
      setCopyState(copied ? "copied" : "failed");
      resetTimerRef.current = setTimeout(() => {
        setCopyState("idle");
        resetTimerRef.current = null;
      }, 2000);
    });
  };

  const label =
    copyState === "copied" ? "Copied" : copyState === "failed" ? "Failed" : "Copy";

  return { copy, label };
}
