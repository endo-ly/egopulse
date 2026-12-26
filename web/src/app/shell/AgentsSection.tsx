import { AgentAvatar } from "../../shared/ui/AgentAvatar";
import { StatusDot } from "../../shared/ui/StatusDot";
import type { AgentEntry } from "../../shared/api/types";

export interface AgentsSectionProps {
  agents: AgentEntry[];
  selectedAgent: string;
  onSelectAgent: (id: string) => void;
  /** Authorized object URLs resolved by the shared avatar hook. */
  avatarUrls?: Readonly<Record<string, string>>;
  /** Agent ids with sessions newer than the last view. */
  unreadAgentIds?: ReadonlySet<string>;
}

export function AgentsSection({
  agents,
  selectedAgent,
  onSelectAgent,
  avatarUrls,
  unreadAgentIds,
}: AgentsSectionProps) {
  return (
    <div className="agents-section">
      <h2 className="eyebrow section-title">Agents</h2>
      <ul className="row-list agents-list">
        {agents.map((agent) => (
          <li key={agent.id}>
            <button
              type="button"
              className={`list-row agent-row ${selectedAgent === agent.id ? "active" : ""}`}
              aria-current={selectedAgent === agent.id ? "true" : undefined}
              onClick={() => onSelectAgent(agent.id)}
            >
              <AgentAvatar name={agent.label} url={avatarUrls?.[agent.id]} size="sm" />
              <span className="agent-label">{agent.label}</span>
              {agent.is_default && <span className="agent-default-tag">Default</span>}
              {unreadAgentIds?.has(agent.id) && <StatusDot tone="unread" />}
            </button>
          </li>
        ))}
      </ul>
    </div>
  );
}
