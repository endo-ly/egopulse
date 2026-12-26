import type { AgentView } from "../../app/router";
import type { SessionEntry } from "../../shared/api/types";
import { ActivitySection } from "./ActivitySection";
import { AgentOverview } from "./AgentOverview";
import { MemorySection } from "./MemorySection";
import { useAgentOutlook } from "./outlook";
import { PromptFileView } from "./PromptFileView";
import { PulseSection } from "./PulseSection";
import { SkillsSection } from "./SkillsSection";

export interface AgentPanelProps {
  agentId: string;
  authToken: string;
  view: AgentView;
  avatarUrl: string | undefined;
  /** Called after the agent's picture changes so lists can refresh. */
  onAvatarChanged: () => void;
  sessions: SessionEntry[];
  onChangeView: (view: AgentView) => void;
  onOpenSession: (sessionKey: string) => void;
  onOpenConfigAgents?: () => void;
}

const HEADINGS = {
  soul: {
    title: "Soul",
    description: "Identity and persona. The agent's SOUL.md wins; otherwise the global SOUL.md is used.",
  },
  rules: {
    title: "Rules",
    description: "AGENTS.md rules. The global file and the agent's file are both injected, in this order.",
  },
  secret: {
    title: "Secret",
    description: "Instructions injected only in secret-scope turns.",
  },
  memory: {
    title: "Memory",
    description: "Long-term memory distilled by sleep batches and injected into every turn.",
  },
  skills: {
    title: "Skills",
    description: "Skills available to every agent, listed in the prompt as a catalog.",
  },
  pulse: {
    title: "Pulse",
    description: "Wakes the agent at set times to check on something.",
  },
} as const;

/** Unified Agent screen: identity, prompt context, memory, and autonomous activity. */
export function AgentPanel(props: AgentPanelProps) {
  const { agentId, authToken, view, avatarUrl, onAvatarChanged, sessions, onChangeView, onOpenSession, onOpenConfigAgents } = props;
  const { pulse, sleep, lastSleep } = useAgentOutlook(agentId, authToken, {
    poll: view.section === "activity",
  });

  if (view.section === "activity") {
    return (
      <ActivitySection
        agentId={agentId}
        authToken={authToken}
        pulse={pulse.data}
        outlook={sleep.data}
        lastSleep={lastSleep.data}
        sessions={sessions}
        run={view.run}
        onOpenRun={(run) => onChangeView({ section: "activity", run })}
        onOpenSession={onOpenSession}
        onOpenIntention={(intentionId) => onChangeView({ section: "pulse", intentionId })}
        onOpenSleep={() => onChangeView({ section: "memory" })}
      />
    );
  }

  // The overview opens with the agent itself, which stands in for a title.
  const heading = view.section === "overview" ? null : HEADINGS[view.section];
  return (
    <div className="screen-panel">
      {heading && (
        <header className="screen-header">
          <div className="screen-header-text">
            <h1 className="panel-title">{heading.title}</h1>
            <p className="panel-description">{heading.description}</p>
          </div>
        </header>
      )}
      <div className="screen-body agent-panel-body">
        <div className="screen-body-inner">
          {view.section === "overview" ? (
            <AgentOverview
              agentId={agentId}
              authToken={authToken}
              avatarUrl={avatarUrl}
              onAvatarChanged={onAvatarChanged}
              sessions={sessions}
              pulse={pulse.data}
              outlook={sleep.data}
              lastSleep={lastSleep.data}
              onChangeView={onChangeView}
              onOpenConfigAgents={onOpenConfigAgents}
            />
          ) : view.section === "soul" || view.section === "rules" || view.section === "secret" ? (
            <PromptFileView key={`${agentId}:${view.section}`} agentId={agentId} authToken={authToken} kind={view.section} />
          ) : view.section === "memory" ? (
            <MemorySection
              agentId={agentId}
              authToken={authToken}
              sleepOutlook={sleep}
              onOpenActivity={() => onChangeView({ section: "activity", run: null })}
              onOpenSleepRun={(runId) => onChangeView({ section: "activity", run: { kind: "sleep", id: runId } })}
            />
          ) : view.section === "skills" ? (
            <SkillsSection authToken={authToken} />
          ) : view.section === "pulse" ? (
            <PulseSection
              agentId={agentId}
              pulse={pulse}
              sessions={sessions}
              intentionId={view.intentionId}
              onSelectIntention={(intentionId) => onChangeView({ section: "pulse", intentionId })}
              onOpenSession={onOpenSession}
              onOpenRun={(runId) => onChangeView({ section: "activity", run: { kind: "pulse", id: runId } })}
            />
          ) : null}
        </div>
      </div>
    </div>
  );
}
