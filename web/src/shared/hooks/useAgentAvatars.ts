import { useEffect, useMemo, useRef, useState } from "react";

import { apiFetchBlob } from "../api/client";
import type { AgentEntry } from "../api/types";

interface AvatarEntry {
  /** The avatar_url the object URL was created from (cache-busted). */
  source: string;
  url: string;
}

/**
 * Resolves each agent's authorized avatar URL into an object URL usable by
 * `<img>` tags: avatar endpoints sit behind bearer auth, which image elements
 * cannot send. Object URLs are refetched only when the server-side version
 * changes and are revoked when the agent loses its avatar.
 */
export function useAgentAvatars(
  agents: AgentEntry[],
  authToken: string,
): Record<string, string> {
  const [avatars, setAvatars] = useState<Record<string, AvatarEntry>>({});
  const avatarsRef = useRef<Record<string, AvatarEntry>>({});
  const agentsRef = useRef(agents);
  agentsRef.current = agents;

  // Reconcile on id:url content, not array identity, so a parent re-render
  // with a freshly built list never triggers a redundant refetch loop.
  const avatarKey = useMemo(
    () =>
      agents.map((agent) => `${agent.id}:${agent.avatar_url ?? ""}`).join("|"),
    [agents],
  );

  useEffect(() => {
    let cancelled = false;
    let pendingUrls: string[] = [];
    const controller = new AbortController();

    void (async () => {
      const previous = avatarsRef.current;
      const next: Record<string, AvatarEntry> = {};
      for (const agent of agentsRef.current) {
        if (!agent.avatar_url) continue;
        const existing = previous[agent.id];
        if (existing && existing.source === agent.avatar_url) {
          next[agent.id] = existing;
          continue;
        }
        try {
          const blob = await apiFetchBlob(
            agent.avatar_url,
            authToken,
            controller.signal,
          );
          if (cancelled) return;
          const url = URL.createObjectURL(blob);
          pendingUrls.push(url);
          next[agent.id] = {
            source: agent.avatar_url,
            url,
          };
        } catch {
          if (cancelled) return;
          // Avatar failures are cosmetic; the letter avatar remains.
        }
      }

      if (cancelled) return;
      for (const [agentId, entry] of Object.entries(previous)) {
        if (next[agentId]?.url !== entry.url) {
          URL.revokeObjectURL(entry.url);
        }
      }
      avatarsRef.current = next;
      pendingUrls = [];
      setAvatars(next);
    })();

    return () => {
      cancelled = true;
      controller.abort();
      for (const url of pendingUrls) {
        URL.revokeObjectURL(url);
      }
      pendingUrls = [];
    };
  }, [avatarKey, authToken]);

  useEffect(
    () => () => {
      for (const entry of Object.values(avatarsRef.current)) {
        URL.revokeObjectURL(entry.url);
      }
      avatarsRef.current = {};
    },
    [],
  );

  // Stable identity: consumers use this as a memo boundary.
  return useMemo(
    () =>
      Object.fromEntries(
        Object.entries(avatars).map(([agentId, entry]) => [agentId, entry.url]),
      ),
    [avatars],
  );
}
