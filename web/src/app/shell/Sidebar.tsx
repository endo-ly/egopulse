import type { ReactNode } from "react";
import { IconButton } from "../../shared/ui/Button";
import { CHEVRON_LEFT_ICON, CHEVRON_RIGHT_ICON, SEARCH_ICON } from "../../shared/ui/icons";
import { StatusDot } from "../../shared/ui/StatusDot";
import { healthLabel, healthTone, type HealthStatus } from "../runtimeStatus";
import { AGENT_TABS, GLOBAL_TABS, type NavTab, type TabId } from "../navigation";

export interface SidebarProps {
  activeTab: TabId;
  onTabChange: (tab: TabId) => void;
  onOpenPalette: () => void;
  agents?: ReactNode;
  /** Screen-specific section below the agent list (sessions, agent sections, …). */
  context?: ReactNode;
  healthStatus?: HealthStatus;
  agentAttention?: boolean;
  collapsed?: boolean;
  onToggleCollapse?: () => void;
}

function navIcon(path: string): ReactNode {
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

const CHAT_ICON_PATH = "M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z";
/** An ID card: the agent's identity, memory, and abilities. */
const AGENT_ICON_PATH =
  "M5 4h14a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2zM7 11a2 2 0 1 0 4 0a2 2 0 1 0-4 0M6 16.5c.6-1.2 1.7-2 3-2s2.4.8 3 2M14 10h4M14 14h3";
const METRICS_ICON_PATH = "M18 20V10M12 20V4M6 20v-6";
const CONFIG_ICON_PATH =
  "M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2zM15 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0z";

const TAB_ICON_PATHS: Record<TabId, string> = {
  chat: CHAT_ICON_PATH,
  agent: AGENT_ICON_PATH,
  metrics: METRICS_ICON_PATH,
  config: CONFIG_ICON_PATH,
};

export function Sidebar({
  activeTab,
  onTabChange,
  onOpenPalette,
  agents,
  context,
  healthStatus = "ok",
  agentAttention = false,
  collapsed = false,
  onToggleCollapse,
}: SidebarProps) {
  const tabTitle = (tab: NavTab): string | undefined => {
    if (tab.disabled) return `${tab.label} — coming soon`;
    return collapsed ? tab.label : undefined;
  };

  return (
    <nav className={`sidebar-nav ${collapsed ? "collapsed" : ""}`} aria-label="Sidebar">
      <div className="sidebar-brand">
        {collapsed ? (
          <span className="sidebar-brand-name" aria-hidden="true">
            E
          </span>
        ) : (
          <>
            <span className="sidebar-brand-name">EgoPulse</span>
            <IconButton
              className="sidebar-brand-search"
              onClick={onOpenPalette}
              aria-label="Open command palette"
              title="Search or jump… (⌘K)"
            >
              {SEARCH_ICON}
            </IconButton>
          </>
        )}
        {onToggleCollapse && !collapsed && (
          <IconButton aria-label="Collapse sidebar" onClick={onToggleCollapse}>
            {CHEVRON_LEFT_ICON}
          </IconButton>
        )}
        {onToggleCollapse && collapsed && (
          <IconButton aria-label="Expand sidebar" onClick={onToggleCollapse}>
            {CHEVRON_RIGHT_ICON}
          </IconButton>
        )}
      </div>

      <div className="sidebar-nav-list" aria-label="Primary navigation">
        {AGENT_TABS.map((tab) => (
          <button
            key={tab.id}
            type="button"
            className={`nav-row ${activeTab === tab.id ? "active" : ""}`}
            aria-current={activeTab === tab.id ? "page" : undefined}
            disabled={tab.disabled}
            aria-label={tab.id === "agent" && agentAttention ? "Agent (needs attention)" : undefined}
            title={tabTitle(tab)}
            onClick={() => onTabChange(tab.id)}
          >
            <span className="nav-row-icon">
              {navIcon(TAB_ICON_PATHS[tab.id])}
              {tab.id === "agent" && agentAttention && (
                <span className="nav-row-dot" aria-hidden="true" />
              )}
            </span>
            <span className="nav-row-label">{tab.label}</span>
          </button>
        ))}
      </div>

      {!collapsed && (
        <div className="sidebar-body">
          {agents}
          {context}
        </div>
      )}

      <div className="sidebar-footer">
        <div className="sidebar-runtime-status" title={healthLabel(healthStatus)}>
          <StatusDot tone={healthTone(healthStatus)} />
          {!collapsed && (
            <span className="sidebar-runtime-text">{healthLabel(healthStatus)}</span>
          )}
        </div>
        {GLOBAL_TABS.map((tab) => (
          <IconButton
            key={tab.id}
            size="md"
            disabled={tab.disabled}
            aria-label={tab.label}
            aria-current={activeTab === tab.id ? "page" : undefined}
            title={tab.label}
            onClick={() => onTabChange(tab.id)}
          >
            {navIcon(TAB_ICON_PATHS[tab.id])}
          </IconButton>
        ))}
      </div>
    </nav>
  );
}
