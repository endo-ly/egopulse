import { useEffect, useRef, useState } from "react";

import { IconButton } from "./Button";
import { CLOSE_ICON } from "./icons";
import { StatusDot } from "./StatusDot";

export type ToastTone = "info" | "success" | "error" | "warning";

export interface ToastProps {
  tone: ToastTone;
  message: string;
  onClose: () => void;
}

const DURATION_MS: Record<ToastTone, number> = {
  info: 4000,
  success: 4000,
  warning: 6000,
  error: 8000,
};

export function Toast({ tone, message, onClose }: ToastProps) {
  const [paused, setPaused] = useState(false);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const remainingRef = useRef(DURATION_MS[tone]);
  const contentRef = useRef({ tone, message });

  // Hovering stops the clock; leaving resumes it with the time that was left.
  // A new tone or message starts a fresh window at its own duration.
  useEffect(() => {
    if (
      contentRef.current.tone !== tone ||
      contentRef.current.message !== message
    ) {
      contentRef.current = { tone, message };
      remainingRef.current = DURATION_MS[tone];
    }
    if (paused) return;
    const startedAt = performance.now();
    const timer = setTimeout(() => onCloseRef.current(), remainingRef.current);
    return () => {
      clearTimeout(timer);
      remainingRef.current -= performance.now() - startedAt;
    };
  }, [paused, tone, message]);

  const role = tone === "error" || tone === "warning" ? "alert" : "status";

  return (
    <div
      className="toast"
      role={role}
      onMouseEnter={() => setPaused(true)}
      onMouseLeave={() => setPaused(false)}
    >
      {tone !== "info" && <StatusDot tone={tone} />}
      <span className="toast-message">{message}</span>
      <IconButton size="xs" onClick={onClose} aria-label="Close notification">
        {CLOSE_ICON}
      </IconButton>
    </div>
  );
}
