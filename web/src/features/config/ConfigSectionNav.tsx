import { usePushState } from "../../shared/push/usePushState";
import { useRuntimeStatus } from "../metrics/metricsQuery";
import { CONFIG_SECTIONS, SECTION_INFO, scrollToConfigSection, sectionSummary, type ConfigSection } from "./configSections";
import { useRuntimeConfig } from "./configQuery";
import { summarizeMcp } from "./mcpStatus";

export interface ConfigSectionNavProps {
  authToken: string;
  /** The section currently under the page's sticky bar. */
  activeSection: ConfigSection;
  onSelectSection: (section: ConfigSection) => void;
}

/** Sidebar context for Config: every section with its current state. */
export function ConfigSectionNav({ authToken, activeSection, onSelectSection }: ConfigSectionNavProps) {
  const config = useRuntimeConfig(authToken);
  const status = useRuntimeStatus(authToken);
  const pushState = usePushState();
  const mcp = summarizeMcp(status.data);

  return (
    <nav className="context-nav" aria-label="Config sections">
      <h2 className="eyebrow section-title">Sections</h2>
      <ul className="row-list">
        {CONFIG_SECTIONS.map((id) => {
          const current = id === activeSection;
          const summary = config.data ? sectionSummary(id, config.data, mcp, pushState) : null;
          return (
            <li key={id} className={id === "yaml" ? "context-divider-before" : undefined}>
              <button
                type="button"
                className={`list-row context-row ${current ? "active" : ""}`}
                aria-current={current ? "location" : undefined}
                onClick={() => {
                  scrollToConfigSection(id);
                  onSelectSection(id);
                }}
              >
                <span className="context-text">
                  <span className="context-title">{SECTION_INFO[id].label}</span>
                  {summary && (
                    <span className={`context-sub ${summary.tone ? `tone-${summary.tone}` : ""}`}>{summary.text}</span>
                  )}
                </span>
              </button>
            </li>
          );
        })}
      </ul>
    </nav>
  );
}
