import { useMemo } from "react";

import type { AgentEntry } from "../api/types";
import { useBlobObjectUrls } from "./useBlobObjectUrls";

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
  const sources = useMemo(() => {
    const next: Record<string, string> = {};
    for (const agent of agents) {
      if (agent.avatar_url) {
        next[agent.id] = agent.avatar_url;
      }
    }
    return next;
  }, [agents]);

  return useBlobObjectUrls(sources, authToken);
}
