import { useServerState } from "../../shared/hooks/useServerState";

/** Prefix shared by every Agent screen query, so one refresh reloads them all. */
export const AGENT_QUERY_PREFIX = "agent-screen:";

/** The cache key of one Agent screen query. */
export function agentQueryKey(authToken: string, parts: string[]): string {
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
  parts: string[],
  fetcher: () => Promise<T>,
  { pollIntervalMs }: AgentQueryOptions = {},
) {
  return useServerState(agentQueryKey(authToken, parts), fetcher, {
    pollIntervalMs,
    revalidateOnMount: true,
  });
}
