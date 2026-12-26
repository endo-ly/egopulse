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
  const remainingRef = useRef(DURATION_MS[tone]);

  // Hovering stops the clock; leaving resumes it with the time that was left.
  useEffect(() => {
    if (paused) return;
    const startedAt = performance.now();
    const timer = setTimeout(onClose, remainingRef.current);
    return () => {
      clearTimeout(timer);
      remainingRef.current -= performance.now() - startedAt;
    };
  }, [paused, onClose]);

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
