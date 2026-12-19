import { useEffect, useState } from "react";

function resolveStartMs(startedAt?: string): number {
  const now = Date.now();
  if (!startedAt) return now;
  const parsed = Date.parse(startedAt);
  if (!Number.isFinite(parsed) || parsed > now) return now;
  return parsed;
}

/** Tracks elapsed milliseconds once per second while `active` is true. */
export function useElapsedMs(active: boolean, startedAt?: string): number | null {
  const [elapsed, setElapsed] = useState<number | null>(() =>
    active ? Math.max(0, Date.now() - resolveStartMs(startedAt)) : null,
  );

  useEffect(() => {
    if (!active) {
      setElapsed(null);
      return;
    }
    const startMs = resolveStartMs(startedAt);
    const update = () => setElapsed(Math.max(0, Date.now() - startMs));
    update();
    const timer = setInterval(update, 1000);
    return () => clearInterval(timer);
  }, [active, startedAt]);

  return elapsed;
}

export function formatElapsed(ms: number | null): string {
  if (ms == null || ms < 1000) return "";
  const totalSeconds = Math.floor(ms / 1000);
  if (totalSeconds < 60) return `${totalSeconds}s`;
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}m ${String(seconds).padStart(2, "0")}s`;
}
