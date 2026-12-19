import { useMemo, type ReactNode } from "react";

import { AGENT_ACTIVITY, type AgentSection, type AgentView } from "../../app/router";
import { fetchAgentProfile, fetchMemoryHistory } from "../../shared/api/agents";
import { fetchPulseRuns } from "../../shared/api/pulse";
import { WORKED_SLEEP_STATUSES, fetchSleepRuns } from "../../shared/api/sleep";
import type {
  AgentProfile,
  AgentPulse,
  MemoryChange,
  PulseRun,
  SessionEntry,
  SleepOutlook,
  SleepRun,
} from "../../shared/api/types";
import { countLineChanges } from "../../shared/lib/diff";
import { channelLabel, formatRelativeTime } from "../../shared/lib/format";
import { QueryState } from "../../shared/ui/QueryState";
import { StatusDot } from "../../shared/ui/StatusDot";
import { useAgentQuery } from "./agentQuery";
import { isSleepScheduled, sleepWillRun, upcomingItems, type UpcomingItem } from "./outlook";
import { LaneGlyph, OutcomeLabel, ProblemsBanner } from "./parts";
import { formatChars, llmSourceKey, totalMemoryChars } from "./profileFormat";
import { pulseTone, statusLabel, statusTone, triggerLabel } from "./runStatus";
import {
  describeDelivery,
  describeSchedule,
  formatUpcomingTime,
  markdownPreview,
  pulseOutcomeLabel,
} from "./scheduleFormat";
import { isQuiet } from "./timeline";

export interface AgentOverviewProps {
  agentId: string;
  authToken: string;
  avatarUrl: string | undefined;
  /** All sessions; the overview keeps the ones of this agent. */
  sessions: SessionEntry[];
  pulse: AgentPulse | undefined;
  outlook: SleepOutlook | undefined;
  lastSleep: SleepRun | undefined;
  onChangeView: (view: AgentView) => void;
  onOpenConfigAgents?: () => void;
}

const RECENT_ACTIVITY = 5;
const UP_NEXT_LIMIT = 3;
const PULSE_RECENT_PAGE = 20;

/** The agent at a glance: alerts, identity, usage, model, prompt makeup, upcoming and recent activity. */
export function AgentOverview(props: AgentOverviewProps) {
  const { agentId, authToken, pulse, outlook, lastSleep, onChangeView } = props;
  const profileState = useAgentQuery(authToken, ["profile", agentId], () =>
    fetchAgentProfile(agentId, authToken),
  );
  const historyState = useAgentQuery(authToken, ["memory-history", agentId], () =>
    fetchMemoryHistory(agentId, authToken),
  );
  // Separate key from Timeline's unfiltered `sleep-runs` page so worked-only
  // filtering never overwrites the full timeline cache.
  const sleepRunsState = useAgentQuery(authToken, ["sleep-runs-worked", agentId], () =>
    fetchSleepRuns(agentId, authToken, { limit: RECENT_ACTIVITY, statuses: WORKED_SLEEP_STATUSES }),
  );
  // Reuses Timeline's `pulse-runs` cache and filters out quiet firings.
  const pulseRunsState = useAgentQuery(authToken, ["pulse-runs", agentId], () =>
    fetchPulseRuns(agentId, authToken, { limit: PULSE_RECENT_PAGE }),
  );

  const agentSessions = useMemo(
    () => props.sessions.filter((session) => session.agent_id === agentId),
    [agentId, props.sessions],
  );

  return (
    <QueryState state={profileState}>
      {(profile) => (
        <div className="agent-overview">
          <ProblemsBanner
            agentId={agentId}
            pulse={pulse}
            lastSleep={lastSleep}
            onOpenRun={(run) => onChangeView({ section: "activity", run })}
          />
          <Hero profile={profile} avatarUrl={props.avatarUrl} />
          <Stats
            profile={profile}
            sessions={agentSessions}
            outlook={outlook}
            lastMemoryChange={historyState.data?.[0]}
          />
          <div className="agent-overview-grid">
            <ModelCard profile={profile} onOpenConfigAgents={props.onOpenConfigAgents} />
            <PromptCard profile={profile} onSelectSection={(section) => onChangeView({ section })} />
          </div>
          {pulse && outlook && (
            <UpNextCard
              pulse={pulse}
              outlook={outlook}
              sessions={props.sessions}
              onChangeView={onChangeView}
            />
          )}
          <ActivityCard
            pulseRuns={pulseRunsState.data?.runs ?? []}
            sleepRuns={sleepRunsState.data?.runs ?? []}
            changes={historyState.data ?? []}
            onChangeView={onChangeView}
          />
        </div>
      )}
    </QueryState>
  );
}

function Card({
  title,
  action,
  children,
}: {
  title: string;
  action?: ReactNode;
  children: ReactNode;
}) {
  const id = `agent-card-${title.toLowerCase().replace(/\s+/g, "-")}`;
  return (
    <section className="agent-card" aria-labelledby={id}>
      <div className={action ? "agent-card-head" : undefined}>
        <h2 id={id} className="run-section-title">
          {title}
        </h2>
        {action}
      </div>
      {children}
    </section>
  );
}

function Hero({ profile, avatarUrl }: { profile: AgentProfile; avatarUrl: string | undefined }) {
  const primary = profile.llm[0];
  const bindings = [
    ["Discord", profile.bindings.discord_bot],
    ["Telegram", profile.bindings.telegram_bot],
  ].filter((binding): binding is [string, string] => binding[1] !== null);

  return (
    <section className="agent-hero" aria-label={profile.label}>
      <span className="agent-hero-avatar" aria-hidden="true">
        {avatarUrl ? <img src={avatarUrl} alt="" /> : profile.label.slice(0, 1).toUpperCase()}
      </span>
      <div className="agent-hero-text">
        <div className="agent-hero-name">
          <h2>{profile.label}</h2>
          {profile.is_default && <span className="agent-default-tag">default</span>}
        </div>
        <p className="agent-hero-meta">
          <code>{profile.id}</code>
          {primary && (
            <span>
              {primary.provider} / {primary.model}
            </span>
          )}
          {profile.reasoning_effort && <span>effort {profile.reasoning_effort}</span>}
        </p>
        <ul className="agent-hero-bindings">
          {bindings.length === 0 ? (
            <li className="agent-hero-binding muted">No bot bindings</li>
          ) : (
            bindings.map(([channel, bot]) => (
              <li key={channel} className="agent-hero-binding">
                {channel} <code>{bot}</code>
              </li>
            ))
          )}
        </ul>
      </div>
    </section>
  );
}

function Stats({
  profile,
  sessions,
  outlook,
  lastMemoryChange,
}: {
  profile: AgentProfile;
  sessions: SessionEntry[];
  outlook: SleepOutlook | undefined;
  lastMemoryChange: MemoryChange | undefined;
}) {
  const active = sessions.filter((session) => !session.archived);
  const counts = new Map<string, number>();
  for (const session of active) counts.set(session.channel, (counts.get(session.channel) ?? 0) + 1);
  const byChannel = [...counts].sort((a, b) => b[1] - a[1]);
  const lastActive = sessions.reduce((latest, session) => Math.max(latest, session.last_message_time), 0);
  const memoryChars = totalMemoryChars(profile);
  const sleepHint = isSleepScheduled(outlook)
    ? `Sleep ${outlook.pending_messages}/${outlook.threshold + 1} msgs`
    : lastMemoryChange
      ? `${lastMemoryChange.file} updated ${formatRelativeTime(lastMemoryChange.created_at)}`
      : "No sleep changes yet";

  return (
    <dl className="agent-stats">
      <Stat
        label="Sessions"
        value={String(active.length)}
        hint={byChannel.map(([channel, count]) => `${channelLabel(channel)} ${count}`).join(" · ") || "None yet"}
      />
      <Stat
        label="Last active"
        value={lastActive > 0 ? formatRelativeTime(new Date(lastActive).toISOString()) : "—"}
        hint={lastActive > 0 ? new Date(lastActive).toLocaleString() : "No conversations yet"}
      />
      <Stat label="Memory" value={memoryChars > 0 ? formatChars(memoryChars) : "Empty"} hint={sleepHint} />
      <Stat label="Skills" value={String(profile.prompt_sources.skills)} hint="Shared by all agents" />
    </dl>
  );
}

function Stat({ label, value, hint }: { label: string; value: string; hint: string }) {
  return (
    <div className="agent-stat">
      <dt>{label}</dt>
      <dd className="agent-stat-value">{value}</dd>
      <dd className="agent-stat-hint" title={hint}>
        {hint}
      </dd>
    </div>
  );
}

function ModelCard({
  profile,
  onOpenConfigAgents,
}: {
  profile: AgentProfile;
  onOpenConfigAgents?: () => void;
}) {
  const defaultLabel = profile.llm.length > 1 ? "Other channels" : "All channels";
  return (
    <Card
      title="Model"
      action={
        onOpenConfigAgents ? (
          <button type="button" className="text-link" onClick={onOpenConfigAgents}>
            Edit in Config
          </button>
        ) : undefined
      }
    >
      <table className="agent-model-table">
        <thead>
          <tr>
            <th scope="col">Channel</th>
            <th scope="col">Model</th>
            <th scope="col">Set by</th>
          </tr>
        </thead>
        <tbody>
          {profile.llm.map((row) => {
            const providerKey = llmSourceKey(row.provider_source, profile.id, row, "provider");
            const modelKey = llmSourceKey(row.model_source, profile.id, row, "model");
            return (
              <tr key={row.channel ?? ""}>
                <th scope="row">{row.channel ?? defaultLabel}</th>
                <td>
                  <span className="agent-model-name">{row.model}</span>
                  <span className="agent-model-provider">{row.provider}</span>
                </td>
                <td>
                  <code className="agent-config-key">{modelKey}</code>
                  {providerKey !== modelKey && (
                    <code className="agent-config-key" title="Provider">
                      {providerKey}
                    </code>
                  )}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
      <p className="agent-card-note">
        Reasoning effort <strong>{profile.reasoning_effort ?? "default"}</strong>
      </p>
    </Card>
  );
}

interface PromptPart {
  section: AgentSection;
  label: string;
  chars: number;
  detail: string;
}

function PromptCard({
  profile,
  onSelectSection,
}: {
  profile: AgentProfile;
  onSelectSection: (section: "soul" | "rules" | "secret" | "memory") => void;
}) {
  const { soul, rules, secret, skills } = profile.prompt_sources;
  const parts: (PromptPart & { section: "soul" | "rules" | "memory" })[] = [
    { section: "soul", label: "Soul", chars: soul?.chars ?? 0, detail: soul?.path ?? "Not set" },
    {
      section: "rules",
      label: "Rules",
      chars: rules.reduce((sum, source) => sum + source.chars, 0),
      detail: rules.length > 0 ? rules.map((source) => source.path).join(" + ") : "None",
    },
    { section: "memory", label: "Memory", chars: totalMemoryChars(profile), detail: "episodic + semantic" },
  ];
  const total = parts.reduce((sum, part) => sum + part.chars, 0);

  return (
    <Card title="System prompt">
      <div className="prompt-bar" role="img" aria-label={`${formatChars(total)} of agent-specific context`}>
        {parts
          .filter((part) => part.chars > 0)
          .map((part) => (
            <span key={part.section} data-part={part.section} style={{ flexGrow: part.chars }} />
          ))}
      </div>
      <ul className="prompt-parts">
        {parts.map((part) => (
          <li key={part.section}>
            <button type="button" className="prompt-part" onClick={() => onSelectSection(part.section)}>
              <span className="prompt-part-swatch" data-part={part.section} aria-hidden="true" />
              <span className="prompt-part-label">{part.label}</span>
              <span className="prompt-part-detail">{part.detail}</span>
              <span className="prompt-part-size">{part.chars > 0 ? formatChars(part.chars) : "—"}</span>
            </button>
          </li>
        ))}
      </ul>
      <p className="agent-card-note">
        {secret.exists ? (
          <>
            <button type="button" className="text-link" onClick={() => onSelectSection("secret")}>
              SECRET.md
            </button>{" "}
            is added in secret-scope turns.{" "}
          </>
        ) : null}
        The catalog of {skills} skills is added to every turn.
      </p>
    </Card>
  );
}

function UpNextCard({
  pulse,
  outlook,
  sessions,
  onChangeView,
}: {
  pulse: AgentPulse;
  outlook: SleepOutlook;
  sessions: readonly SessionEntry[];
  onChangeView: (view: AgentView) => void;
}) {
  const items = upcomingItems(pulse, outlook).slice(0, UP_NEXT_LIMIT);
  return (
    <Card
      title="Up next"
      action={
        <button type="button" className="text-link" onClick={() => onChangeView(AGENT_ACTIVITY)}>
          View activity
        </button>
      }
    >
      {items.length === 0 ? (
        <p className="agent-card-note">Nothing scheduled.</p>
      ) : (
        <ul className="agent-activity">
          {items.map((item) => (
            <UpNextRow
              key={item.kind === "pulse" ? `pulse:${item.intention.id}` : "sleep"}
              item={item}
              pulse={pulse}
              sessions={sessions}
              onClick={() =>
                onChangeView(
                  item.kind === "pulse"
                    ? { section: "pulse", intentionId: item.intention.id }
                    : { section: "memory" },
                )
              }
            />
          ))}
        </ul>
      )}
    </Card>
  );
}

function UpNextRow({
  item,
  pulse,
  sessions,
  onClick,
}: {
  item: UpcomingItem;
  pulse: AgentPulse;
  sessions: readonly SessionEntry[];
  onClick: () => void;
}) {
  const when = item.at === null ? "Due now" : formatUpcomingTime(item.at);
  if (item.kind === "sleep") {
    const { pending_messages: pending, threshold } = item.outlook;
    const willRun = sleepWillRun(item.outlook);
    return (
      <li>
        <button type="button" className="agent-activity-row" onClick={onClick}>
          <LaneGlyph kind="sleep" />
          <span className="agent-activity-title">Sleep</span>
          <span className="agent-activity-detail">
            <OutcomeLabel tone={willRun ? "success" : "idle"}>
              {willRun ? "Expected to run" : "Likely to skip"}
            </OutcomeLabel>{" "}
            · {pending}/{threshold + 1} msgs
          </span>
          <time dateTime={item.at ?? undefined}>{when}</time>
        </button>
      </li>
    );
  }
  const delivery = describeDelivery(item.intention, pulse.default_delivery, sessions);
  return (
    <li>
      <button type="button" className="agent-activity-row" onClick={onClick}>
        <LaneGlyph kind="pulse" />
        <span className="agent-activity-title">{item.intention.id}</span>
        <span className="agent-activity-detail">
          {delivery.sessionKey === null ? (
            <>
              <OutcomeLabel tone="warning">Not deliverable</OutcomeLabel> ·{" "}
            </>
          ) : null}
          {describeSchedule(item.intention.schedule)} → {delivery.label}
        </span>
        <time dateTime={item.at ?? undefined}>{when}</time>
      </button>
    </li>
  );
}

type Activity =
  | { kind: "pulse"; at: string; run: PulseRun }
  | { kind: "sleep"; at: string; run: SleepRun }
  | { kind: "memory"; at: string; change: MemoryChange };

function pulseActivityDetail(run: PulseRun): string {
  const outcome = pulseOutcomeLabel(run);
  if (run.status === "failed" || run.status === "skipped") {
    return run.error_message ? `${outcome} · ${run.error_message}` : outcome;
  }
  if (run.output_kind === "notify" && run.output_text) {
    const preview = markdownPreview(run.output_text);
    return preview ? `${outcome} · ${preview}` : outcome;
  }
  return outcome;
}

function ActivityCard({
  pulseRuns,
  sleepRuns,
  changes,
  onChangeView,
}: {
  pulseRuns: PulseRun[];
  sleepRuns: SleepRun[];
  changes: MemoryChange[];
  onChangeView: (view: AgentView) => void;
}) {
  const items: Activity[] = [
    ...pulseRuns
      .filter((run) => !isQuiet({ kind: "pulse", run }))
      .map((run): Activity => ({ kind: "pulse", at: run.started_at, run })),
    ...sleepRuns.map((run): Activity => ({ kind: "sleep", at: run.started_at, run })),
    ...changes.map((change): Activity => ({ kind: "memory", at: change.created_at, change })),
  ]
    .sort((a, b) => Date.parse(b.at) - Date.parse(a.at))
    .slice(0, RECENT_ACTIVITY);

  return (
    <Card
      title="Recent activity"
      action={
        <button type="button" className="text-link" onClick={() => onChangeView(AGENT_ACTIVITY)}>
          View all
        </button>
      }
    >
      {items.length === 0 ? (
        <p className="agent-card-note">No Pulse runs, sleep runs, or memory changes yet.</p>
      ) : (
        <ul className="agent-activity">
          {items.map((item) => {
            if (item.kind === "pulse") {
              return (
                <li key={`pulse:${item.run.id}`}>
                  <button
                    type="button"
                    className="agent-activity-row"
                    onClick={() => onChangeView({ section: "activity", run: { kind: "pulse", id: item.run.id } })}
                  >
                    <StatusDot tone={pulseTone(item.run.status)} />
                    <span className="agent-activity-title">Pulse · {item.run.intention_id}</span>
                    <span className="agent-activity-detail">{pulseActivityDetail(item.run)}</span>
                    <time dateTime={item.at}>{formatRelativeTime(item.at)}</time>
                  </button>
                </li>
              );
            }
            if (item.kind === "sleep") {
              return (
                <li key={`sleep:${item.run.id}`}>
                  <button
                    type="button"
                    className="agent-activity-row"
                    onClick={() => onChangeView({ section: "activity", run: { kind: "sleep", id: item.run.id } })}
                  >
                    <StatusDot tone={statusTone(item.run.status)} />
                    <span className="agent-activity-title">Sleep · {triggerLabel(item.run.trigger)}</span>
                    <span className="agent-activity-detail">
                      {statusLabel(item.run.status)} · {item.run.session_count}{" "}
                      {item.run.session_count === 1 ? "session" : "sessions"}
                    </span>
                    <time dateTime={item.at}>{formatRelativeTime(item.at)}</time>
                  </button>
                </li>
              );
            }
            return (
              <li key={`memory:${item.change.run_id}:${item.change.file}`}>
                <button
                  type="button"
                  className="agent-activity-row"
                  onClick={() => onChangeView({ section: "memory" })}
                >
                  <StatusDot tone="idle" />
                  <span className="agent-activity-title">Memory · {item.change.file}</span>
                  <MemoryChangeCount change={item.change} />
                  <time dateTime={item.at}>{formatRelativeTime(item.at)}</time>
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </Card>
  );
}

function MemoryChangeCount({ change }: { change: MemoryChange }) {
  const counts = useMemo(
    () => countLineChanges(change.content_before, change.content_after),
    [change.content_before, change.content_after],
  );
  return (
    <span className="agent-activity-detail tab-switch-count">
      <span className="count-add">+{counts.add}</span> <span className="count-remove">−{counts.remove}</span>
    </span>
  );
}
