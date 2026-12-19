import type { ReactNode } from "react";

import {
  AGENT_ACTIVITY,
  AGENT_PULSE,
  type AgentSection,
  type AgentView,
} from "../../app/router";
import { fetchAgentProfile } from "../../shared/api/agents";
import type { AgentProfile, AgentPulse, SleepOutlook } from "../../shared/api/types";
import { LIST_ICON, PULSE_ICON } from "../../shared/ui/icons";
import { StatusDot } from "../../shared/ui/StatusDot";
import { useAgentQuery } from "./agentQuery";
import { hasAttention, upcomingItems, useAgentOutlook } from "./outlook";
import { formatChars, totalMemoryChars } from "./profileFormat";
import { formatUpcomingTime } from "./scheduleFormat";
import { latestProblems } from "./timeline";

export interface AgentSectionNavProps {
  agentId: string;
  authToken: string;
  section: AgentSection;
  onChangeView: (view: AgentView) => void;
}

function icon(path: string): ReactNode {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d={path} />
    </svg>
  );
}

interface NavItem {
  section: AgentSection;
  view: AgentView;
  label: string;
  icon: ReactNode;
  lane?: "pulse" | "sleep";
  summary: string | null;
  attention?: boolean;
}

function memorySummary(profile: AgentProfile, outlook: SleepOutlook | undefined): string {
  const chars = totalMemoryChars(profile);
  const base = chars === 0 ? "Empty" : formatChars(chars);
  if (outlook?.scheduler_enabled && outlook.targeted && outlook.next_check_at !== null) {
    return `${base} · Sleep ${outlook.pending_messages}/${outlook.threshold + 1}`;
  }
  return base;
}

function activitySummary(pulse: AgentPulse, outlook: SleepOutlook, problems: number): string {
  if (pulse.error !== null) return "PULSE.yaml error";
  if (problems > 0) return `${problems} need${problems === 1 ? "s" : ""} attention`;
  const next = upcomingItems(pulse, outlook)[0];
  if (next === undefined) return "Nothing scheduled";
  return next.at === null ? "Next: due now" : `Next: ${formatUpcomingTime(next.at)}`;
}

function pulseSummary(pulse: AgentPulse): string {
  if (pulse.error !== null) return "PULSE.yaml error";
  if (!pulse.enabled) return "Off";
  const active = pulse.intentions.filter((intention) => intention.enabled).length;
  return `${active} of ${pulse.intentions.length} active`;
}

/** Sidebar context for the unified Agent screen: Overview, Context, and Autonomy. */
export function AgentSectionNav({ agentId, authToken, section, onChangeView }: AgentSectionNavProps) {
  const profile = useAgentQuery(authToken, ["profile", agentId], () =>
    fetchAgentProfile(agentId, authToken),
  ).data;
  // Polling is owned by AgentPanel while Activity is open; the shared cache updates summaries here.
  const { pulse, sleep, lastSleep } = useAgentOutlook(agentId, authToken, { poll: false });
  const problemCount = latestProblems(pulse.data, lastSleep.data).length;
  const attention = hasAttention(pulse.data, lastSleep.data);

  const overviewItem: NavItem = {
    section: "overview",
    view: { section: "overview" },
    label: "Overview",
    icon: icon("M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z"),
    summary: profile ? (profile.llm[0]?.model ?? "") : null,
    attention,
  };

  const contextItems: NavItem[] = [
    {
      section: "soul",
      view: { section: "soul" },
      label: "Soul",
      icon: icon("M20.8 4.6a5.5 5.5 0 0 0-7.8 0L12 5.7l-1-1.1a5.5 5.5 0 0 0-7.8 7.8L12 21.2l8.8-8.8a5.5 5.5 0 0 0 0-7.8z"),
      summary: profile ? (profile.prompt_sources.soul?.path ?? "Not set") : null,
    },
    {
      section: "rules",
      view: { section: "rules" },
      label: "Rules",
      icon: icon("M8 6h13M8 12h13M8 18h13M3 6h.01M3 12h.01M3 18h.01"),
      summary: profile
        ? profile.prompt_sources.rules.length === 0
          ? "None"
          : `${profile.prompt_sources.rules.length} AGENTS.md`
        : null,
    },
    {
      section: "secret",
      view: { section: "secret" },
      label: "Secret",
      icon: icon("M5 11h14v10H5zM8 11V7a4 4 0 0 1 8 0v4"),
      summary: profile ? (profile.prompt_sources.secret.exists ? "Secret-scope turns only" : "Not created") : null,
    },
    {
      section: "memory",
      view: { section: "memory" },
      label: "Memory",
      icon: icon("M21 12.8A9 9 0 1 1 11.2 3a7 7 0 0 0 9.8 9.8Z"),
      summary: profile ? memorySummary(profile, sleep.data) : null,
    },
    {
      section: "skills",
      view: { section: "skills" },
      label: "Skills",
      icon: icon("M4 19.5A2.5 2.5 0 0 1 6.5 17H20V3H6.5A2.5 2.5 0 0 0 4 5.5v14zM4 19.5A2.5 2.5 0 0 0 6.5 22H20v-5"),
      summary: profile ? `${profile.prompt_sources.skills} available` : null,
    },
  ];

  const autonomyItems: NavItem[] = [
    {
      section: "activity",
      view: AGENT_ACTIVITY,
      label: "Activity",
      icon: LIST_ICON,
      summary: pulse.data && sleep.data ? activitySummary(pulse.data, sleep.data, problemCount) : null,
      attention,
    },
    {
      section: "pulse",
      view: AGENT_PULSE,
      label: "Pulse",
      icon: PULSE_ICON,
      lane: "pulse",
      summary: pulse.data ? pulseSummary(pulse.data) : null,
      attention: Boolean(pulse.data?.error),
    },
  ];

  const renderItem = (item: NavItem) => {
    const current = item.section === section;
    return (
      <li key={item.section}>
        <button
          type="button"
          className={`context-row ${current ? "active" : ""}`}
          aria-current={current ? "page" : undefined}
          onClick={() => onChangeView(item.view)}
        >
          <span className="context-icon" data-lane={item.lane}>
            {item.icon}
          </span>
          <span className="context-text">
            <span className="context-title-row">
              <span className="context-title">{item.label}</span>
              {item.attention && <StatusDot tone="error" />}
            </span>
            {item.summary !== null && <span className="context-sub">{item.summary}</span>}
          </span>
        </button>
      </li>
    );
  };

  return (
    <nav className="agent-section-nav" aria-label="Agent sections">
      <div className="context-scroll">
        <ul className="context-list">{renderItem(overviewItem)}</ul>
        <h2 className="section-title">CONTEXT</h2>
        <ul className="context-list">{contextItems.map(renderItem)}</ul>
        <h2 className="section-title">AUTONOMY</h2>
        <ul className="context-list">{autonomyItems.map(renderItem)}</ul>
      </div>
    </nav>
  );
}
