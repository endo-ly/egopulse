import { useServerState } from "../../shared/hooks/useServerState";

/** Prefix shared by every Agent screen query, so one refresh reloads them all. */
export const AGENT_QUERY_PREFIX = "agent-screen:";

/** How often live Agent screen data is refetched while its tab is visible. */
export const AGENT_ACTIVITY_POLL_MS = 10_000;

/** Key parts of an agent's newest Pulse runs page, one cache entry shared by Overview and Timeline. */
export const pulseRunsQueryKey = (agentId: string) => ["pulse-runs", agentId] as const;

/** The cache key of one Agent screen query. */
export function agentQueryKey(authToken: string, parts: readonly string[]): string {
  return `${AGENT_QUERY_PREFIX}${parts.join(":")}:${authToken}`;
}

export interface AgentQueryOptions {
  /** Poll while the tab is visible when set. */
  pollIntervalMs?: number;
}

/**
 * Fetches Agent screen data. Prompt files, memory, Pulse, and Sleep change
 * outside the UI, so cached data is shown at once and revalidated on every
 * mount. The auth token is part of the key so cached data never leaks across
 * auth identities.
 */
export function useAgentQuery<T>(
  authToken: string,
  parts: readonly string[],
  fetcher: () => Promise<T>,
  { pollIntervalMs }: AgentQueryOptions = {},
) {
  return useServerState(agentQueryKey(authToken, parts), fetcher, {
    pollIntervalMs,
    revalidateOnMount: true,
  });
}
