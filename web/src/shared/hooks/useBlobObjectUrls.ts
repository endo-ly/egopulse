import { useEffect, useMemo, useRef, useState } from "react";

import { apiFetchBlob } from "../api/client";

interface BlobUrlEntry {
  source: string;
  url: string;
}

/**
 * Resolves a keyed map of authenticated URLs into browser Object URLs.
 *
 * Unchanged `(key, source)` pairs retain their existing Object URL across
 * re-renders without refetching. In-flight fetches are aborted on dependency
 * change or unmount, and replaced, removed, or abandoned Object URLs are
 * always revoked.
 */
export function useBlobObjectUrls(
  sources: Record<string, string>,
  authToken: string,
): Record<string, string> {
  const [entries, setEntries] = useState<Record<string, BlobUrlEntry>>({});
  const entriesRef = useRef<Record<string, BlobUrlEntry>>({});
  const sourcesRef = useRef(sources);
  sourcesRef.current = sources;

  // Reconcile on key:source content, not object identity, so callers building
  // a fresh map per render never trigger redundant refetches.
  const sourceKey = useMemo(
    () =>
      Object.entries(sources)
        .map(([key, source]) => `${key}:${source}`)
        .join("|"),
    [sources],
  );

  useEffect(() => {
    let cancelled = false;
    let pendingUrls: string[] = [];
    const controller = new AbortController();

    void (async () => {
      const previous = entriesRef.current;
      const next: Record<string, BlobUrlEntry> = {};
      for (const [key, source] of Object.entries(sourcesRef.current)) {
        if (!source) continue;
        const existing = previous[key];
        if (existing && existing.source === source) {
          next[key] = existing;
          continue;
        }
        try {
          const blob = await apiFetchBlob(source, authToken, controller.signal);
          if (cancelled) return;
          const url = URL.createObjectURL(blob);
          pendingUrls.push(url);
          next[key] = { source, url };
        } catch {
          if (cancelled) return;
          // Failed blob loads omit the entry so callers render their fallback.
        }
      }

      if (cancelled) return;
      for (const [key, entry] of Object.entries(previous)) {
        if (next[key]?.url !== entry.url) {
          URL.revokeObjectURL(entry.url);
        }
      }
      entriesRef.current = next;
      pendingUrls = [];
      setEntries(next);
    })();

    return () => {
      cancelled = true;
      controller.abort();
      for (const url of pendingUrls) {
        URL.revokeObjectURL(url);
      }
      pendingUrls = [];
    };
  }, [sourceKey, authToken]);

  useEffect(
    () => () => {
      for (const entry of Object.values(entriesRef.current)) {
        URL.revokeObjectURL(entry.url);
      }
      entriesRef.current = {};
    },
    [],
  );

  return useMemo(
    () =>
      Object.fromEntries(
        Object.entries(entries).map(([key, entry]) => [key, entry.url]),
      ),
    [entries],
  );
}
