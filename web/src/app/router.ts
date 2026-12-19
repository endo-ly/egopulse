import { isConfigSection, type ConfigSection } from "../features/config/configSections";

/** Agent screen sections; `overview` is the agent's root page. */
export const AGENT_SECTIONS = [
  "overview",
  "soul",
  "rules",
  "secret",
  "memory",
  "skills",
  "activity",
  "pulse",
] as const;
export type AgentSection = (typeof AGENT_SECTIONS)[number];

/** One Pulse or Sleep run. */
export interface RunRef {
  kind: "pulse" | "sleep";
  id: string;
}

/**
 * The Agent screen's section and its detail selection: Activity with an
 * optional open run, Pulse with an optional intention (null for the first),
 * or one of the single-view sections.
 */
export type AgentView =
  | { section: "overview" | "soul" | "rules" | "secret" | "memory" | "skills" }
  | { section: "activity"; run: RunRef | null }
  | { section: "pulse"; intentionId: string | null };

export const AGENT_OVERVIEW: AgentView = { section: "overview" };
export const AGENT_ACTIVITY: AgentView = { section: "activity", run: null };
export const AGENT_PULSE: AgentView = { section: "pulse", intentionId: null };

export function defaultAgentView(section: AgentSection): AgentView {
  if (section === "activity") return AGENT_ACTIVITY;
  if (section === "pulse") return AGENT_PULSE;
  return { section };
}

/** Drops agent-specific detail selections when switching to another agent. */
export function resetAgentViewSelection(view: AgentView): AgentView {
  if (view.section === "activity") return AGENT_ACTIVITY;
  if (view.section === "pulse") return AGENT_PULSE;
  return view;
}

export type AppRoute =
  /** `sessionKey` is null when the session is left to auto-selection. */
  | { tab: "chat"; agentId: string; sessionKey: string | null }
  | { tab: "agent"; agentId: string; view: AgentView }
  | { tab: "metrics" }
  /** `general` is the config root, so it has no segment of its own. */
  | { tab: "config"; section: ConfigSection };

function isRunKind(value: string | undefined): value is RunRef["kind"] {
  return value === "pulse" || value === "sleep";
}

function parseActivityView(tail: string[]): AgentView | null {
  if (tail.length === 0) return AGENT_ACTIVITY;
  if (tail[0] === "runs" && tail.length === 3 && isRunKind(tail[1]) && tail[2]) {
    return { section: "activity", run: { kind: tail[1], id: tail[2] } };
  }
  return null;
}

function parsePulseView(tail: string[]): AgentView | null {
  if (tail.length === 0) return AGENT_PULSE;
  if (tail.length === 1 && tail[0]) return { section: "pulse", intentionId: tail[0] };
  return null;
}

function parseAgentScoped(agentId: string, rest: string[]): AppRoute | null {
  const [scope, ...tail] = rest;
  if (scope === undefined) {
    return { tab: "agent", agentId, view: AGENT_OVERVIEW };
  }
  if (scope === "chat") {
    if (tail.length === 0) return { tab: "chat", agentId, sessionKey: null };
    if (tail.length === 2 && tail[0] === "s" && tail[1]) {
      return { tab: "chat", agentId, sessionKey: tail[1] };
    }
    return null;
  }
  if (scope === "activity") {
    const view = parseActivityView(tail);
    return view ? { tab: "agent", agentId, view } : null;
  }
  if (scope === "pulse") {
    const view = parsePulseView(tail);
    return view ? { tab: "agent", agentId, view } : null;
  }
  // The overview is the agent root, so it has no segment of its own.
  if (
    tail.length === 0 &&
    (scope === "soul" || scope === "rules" || scope === "secret" || scope === "memory" || scope === "skills")
  ) {
    return { tab: "agent", agentId, view: { section: scope } };
  }
  return null;
}

function agentViewPath(view: AgentView): string {
  switch (view.section) {
    case "overview":
      return "";
    case "activity":
      return view.run === null ? "/activity" : `/activity/runs/${view.run.kind}/${view.run.id}`;
    case "pulse":
      return view.intentionId === null ? "/pulse" : `/pulse/${view.intentionId}`;
    default:
      return `/${view.section}`;
  }
}

/**
 * Parses a pathname into an AppRoute. Returns null for paths that don't map to
 * a view.
 */
export function parseRoute(pathname: string): AppRoute | null {
  // A single trailing slash is tolerated; any other empty segment
  // (e.g. `/agents//chat`) does not map to a view.
  const segments = pathname.replace(/\/$/, "").split("/").slice(1);
  if (segments.some((segment) => segment === "")) return null;

  if (segments.length === 0) {
    return { tab: "chat", agentId: "", sessionKey: null };
  }
  if (segments[0] === "agents") {
    const [, agentId, ...rest] = segments;
    return agentId ? parseAgentScoped(agentId, rest) : null;
  }
  if (segments.length === 1 && segments[0] === "metrics") {
    return { tab: "metrics" };
  }
  if (segments[0] === "config" && segments.length <= 2) {
    const section = segments[1] ?? "general";
    if (segments.length === 2 && section === "general") return null;
    return isConfigSection(section) ? { tab: "config", section } : null;
  }
  return null;
}

/**
 * Builds the canonical pathname for a route. Returns null when the route
 * cannot be represented (e.g. an agent-scoped route without an agent).
 */
export function buildRoutePath(route: AppRoute): string | null {
  if (route.tab === "metrics") return "/metrics";
  if (route.tab === "config") {
    return route.section === "general" ? "/config" : `/config/${route.section}`;
  }
  if (!route.agentId) {
    // "/" is the boot view: chat on the default agent, no explicit session.
    return route.tab === "chat" && !route.sessionKey ? "/" : null;
  }
  const base = `/agents/${route.agentId}`;
  switch (route.tab) {
    case "chat":
      return route.sessionKey ? `${base}/chat/s/${route.sessionKey}` : `${base}/chat`;
    case "agent":
      return `${base}${agentViewPath(route.view)}`;
  }
}
