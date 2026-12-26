import { useEffect, useRef, useState, type ReactNode, type RefObject } from "react";

import { patchConfig, type ConfigTarget, type RuntimeConfig } from "../../shared/api/config";
import { invalidateQueries, setQueryData } from "../../shared/hooks/useServerState";
import type { PushState } from "../../shared/push/controller";
import { usePushState } from "../../shared/push/usePushState";
import { QueryState } from "../../shared/ui/QueryState";
import { StatusDot } from "../../shared/ui/StatusDot";
import { Toast } from "../../shared/ui/Toast";
import { useRuntimeStatus } from "../metrics/metricsQuery";
import type { ConfigSectionContext } from "./ConfigCard";
import { configQueryKey, useRuntimeConfig } from "./configQuery";
import {
  CONFIG_SECTIONS,
  SECTION_INFO,
  configSectionElementId,
  pickActiveSection,
  scrollToConfigSection,
  sectionSummary,
  type ConfigSection,
} from "./configSections";
import { ConfigSectionBody } from "./ConfigSections";
import type { EditTarget } from "./configForms";
import { NEW_SPEECH_PROVIDER_CARD, speechProviderCard } from "./speechForms";
import type { FormValues } from "./EditForm";
import { summarizeMcp, type McpStatusSummary } from "./mcpStatus";

export interface ConfigPanelProps {
  authToken: string;
  /** The section the URL points at; it is scrolled to when it changes. */
  section: ConfigSection;
  /** The section currently under the sticky bar, reported by the page. */
  activeSection: ConfigSection | null;
  onSelectSection: (section: ConfigSection) => void;
  onActiveSectionChange: (section: ConfigSection | null) => void;
  onOpenPulse: (agentId: string) => void;
}

/** Where the active-section line sits below the top of the scrolling body. */
const ACTIVE_SECTION_OFFSET = 64;

/**
 * Every runtime setting on one page. Sections are stacked in a fixed order and
 * the sticky bar and sidebar both act as a table of contents: they jump to a
 * section and follow the reader as the page scrolls.
 */
export function ConfigPanel(props: ConfigPanelProps) {
  const config = useRuntimeConfig(props.authToken);
  const status = useRuntimeStatus(props.authToken);
  const pushState = usePushState();
  const [editing, setEditing] = useState<string | null>(null);
  const [toast, setToast] = useState<string | null>(null);
  const bodyRef = useRef<HTMLDivElement>(null);
  const scrolledTo = useRef<ConfigSection | null>(null);
  const active = props.activeSection ?? props.section;

  const reload = () => config.refresh();

  const patch = async (target: ConfigTarget, changes: Record<string, unknown>) => {
    const current = config.data;
    if (!current) return;
    const updated = await patchConfig(props.authToken, target, current.fingerprint, changes);
    setQueryData(configQueryKey(props.authToken), updated);
    // Which agents have a voice depends on the config.
    invalidateQueries("agents");
    setEditing(null);
    setToast("Saved. New turns use the updated config.");
  };

  const save = (edit: EditTarget, changes: FormValues) =>
    patch(edit.target, edit.toPatch ? edit.toPatch(changes) : changes);

  // Scroll to the route's section once the content exists. Polls after that
  // keep the reader where they are.
  useEffect(() => {
    if (!config.data) {
      scrolledTo.current = null;
      return;
    }
    if (scrolledTo.current === props.section) return;
    scrolledTo.current = props.section;
    // The first section is already at the top of a fresh page; scrolling to
    // it would only tuck it under the sticky bar.
    if (props.section === CONFIG_SECTIONS[0] && (bodyRef.current?.scrollTop ?? 0) === 0) return;
    scrollToConfigSection(props.section);
  }, [config.data, props.section]);

  // A card can disappear while its form is open (e.g. the YAML file was
  // edited elsewhere); do not leave every other Edit button disabled.
  useEffect(() => {
    if (editing === null || !config.data) return;
    const exists =
      editing === "general" ||
      editing === "sleep" ||
      editing === "pulse" ||
      editing === "speech" ||
      (editing === NEW_SPEECH_PROVIDER_CARD && config.data.speech.tts.enabled) ||
      config.data.speech.tts.providers.some((provider) => speechProviderCard(provider.id) === editing) ||
      config.data.agents.some((agent) => `agent:${agent.id}` === editing) ||
      config.data.providers.some((provider) => `provider:${provider.id}` === editing);
    if (!exists) setEditing(null);
  }, [config.data, editing]);

  useConfigScrollSpy(bodyRef, config.data?.revision, props.onActiveSectionChange);

  const mcp = summarizeMcp(status.data);

  return (
    <div className="screen-panel">
      <header className="screen-header screen-header-split">
        <div className="screen-header-text">
          <h1 className="panel-title">Config</h1>
          <p className="panel-description">Every runtime setting in one place. Values are shown as they take effect.</p>
        </div>
        {config.data && (
          <div className="config-source" title={`Revision ${config.data.revision}`}>
            <code>{config.data.config_path}</code>
            <span>Revision {config.data.revision}</span>
          </div>
        )}
      </header>
      <div className="screen-body" ref={bodyRef}>
        <QueryState state={config}>
          {(data) => {
            const ctx: ConfigSectionContext = {
              config: data,
              authToken: props.authToken,
              mcp,
              editing,
              onEdit: setEditing,
              onSave: save,
              onPatch: patch,
              onReload: reload,
              onOpenPulse: props.onOpenPulse,
            };
            return (
              <div className="screen-body-inner config-page">
                <ConfigToc
                  config={data}
                  mcp={mcp}
                  pushState={pushState}
                  active={active}
                  onSelect={props.onSelectSection}
                />
                {CONFIG_SECTIONS.map((section) => (
                  <ConfigSectionFrame
                    key={section}
                    section={section}
                    config={data}
                    mcp={mcp}
                    pushState={pushState}
                  >
                    <ConfigSectionBody section={section} ctx={ctx} />
                  </ConfigSectionFrame>
                ))}
              </div>
            );
          }}
        </QueryState>
      </div>
      {toast && (
        <div className="toast-container">
          <Toast tone="success" message={toast} onClose={() => setToast(null)} />
        </div>
      )}
    </div>
  );
}

function ConfigToc({
  config,
  mcp,
  pushState,
  active,
  onSelect,
}: {
  config: RuntimeConfig;
  mcp: McpStatusSummary | null;
  pushState: PushState;
  active: ConfigSection;
  onSelect: (section: ConfigSection) => void;
}) {
  const barRef = useRef<HTMLElement>(null);

  // Keep the active chip visible when the bar scrolls horizontally.
  useEffect(() => {
    const bar = barRef.current;
    if (!bar || bar.scrollWidth <= bar.clientWidth) return;
    const chip = bar.querySelector<HTMLElement>(`[data-section="${active}"]`);
    if (!chip) return;
    const barRect = bar.getBoundingClientRect();
    const chipRect = chip.getBoundingClientRect();
    if (chipRect.left < barRect.left) {
      bar.scrollBy({ left: chipRect.left - barRect.left - 8, behavior: "smooth" });
    } else if (chipRect.right > barRect.right) {
      bar.scrollBy({ left: chipRect.right - barRect.right + 8, behavior: "smooth" });
    }
  }, [active]);

  return (
    <nav ref={barRef} className="config-toc" aria-label="Config sections on this page">
      {CONFIG_SECTIONS.map((section) => {
        const summary = sectionSummary(section, config, mcp, pushState);
        const label = SECTION_INFO[section].label;
        return (
          <button
            key={section}
            type="button"
            data-section={section}
            className={`chip ${section === active ? "on" : ""}`}
            aria-current={section === active ? "location" : undefined}
            title={summary ? `${label}: ${summary.text}` : label}
            onClick={() => {
              scrollToConfigSection(section);
              onSelect(section);
            }}
          >
            {summary?.tone && <StatusDot tone={summary.tone === "danger" ? "error" : "warning"} />}
            <span>{label}</span>
          </button>
        );
      })}
    </nav>
  );
}

function ConfigSectionFrame({
  section,
  config,
  mcp,
  pushState,
  children,
}: {
  section: ConfigSection;
  config: RuntimeConfig;
  mcp: McpStatusSummary | null;
  pushState: PushState;
  children: ReactNode;
}) {
  const info = SECTION_INFO[section];
  const summary = sectionSummary(section, config, mcp, pushState);
  const headingId = `${configSectionElementId(section)}-title`;
  return (
    <section id={configSectionElementId(section)} className="config-section" aria-labelledby={headingId}>
      <header className="config-section-head">
        <div className="config-section-heading">
          <h2 id={headingId} className="section-heading">{info.label}</h2>
          <p className="panel-description">{info.description}</p>
        </div>
        {summary && (
          <span className={`config-section-summary ${summary.tone ?? ""}`}>{summary.text}</span>
        )}
      </header>
      {children}
    </section>
  );
}

/** Reports the section whose heading last crossed the sticky bar. */
function useConfigScrollSpy(
  bodyRef: RefObject<HTMLDivElement | null>,
  revision: number | undefined,
  onActiveChange: (section: ConfigSection | null) => void,
) {
  const last = useRef<ConfigSection | null>(null);
  useEffect(() => {
    const body = bodyRef.current;
    if (!body || revision === undefined) return;
    const update = () => {
      const positions = CONFIG_SECTIONS.flatMap((id) => {
        const element = document.getElementById(configSectionElementId(id));
        return element ? [{ id, top: element.getBoundingClientRect().top }] : [];
      });
      if (positions.length === 0) return;
      const atBottom =
        body.scrollHeight > body.clientHeight &&
        body.scrollTop + body.clientHeight >= body.scrollHeight - 2;
      const next = pickActiveSection(positions, body.getBoundingClientRect().top + ACTIVE_SECTION_OFFSET, atBottom);
      if (last.current === next) return;
      last.current = next;
      onActiveChange(next);
    };
    body.addEventListener("scroll", update, { passive: true });
    update();
    return () => body.removeEventListener("scroll", update);
  }, [bodyRef, revision, onActiveChange]);
}
