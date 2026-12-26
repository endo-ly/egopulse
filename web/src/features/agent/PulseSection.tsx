import type { AgentPulse, PulseIntention, SessionEntry } from "../../shared/api/types";
import { channelLabel, formatRelativeTime } from "../../shared/lib/format";
import { TextLink } from "../../shared/ui/Button";
import { EmptyState } from "../../shared/ui/EmptyState";
import { PULSE_ICON } from "../../shared/ui/icons";
import { QueryState } from "../../shared/ui/QueryState";
import { StatusDot } from "../../shared/ui/StatusDot";
import { DocumentCard } from "./DocumentCard";
import { MetaLine, OutcomeLabel, PulseParseErrorNotice } from "./parts";
import { pulseTone } from "./runStatus";
import {
  describeDelivery,
  describeNextDue,
  describeNextDueInList,
  describeSchedule,
  formatRunTime,
  pulseOutcomeLabel,
} from "./scheduleFormat";

export interface PulseSectionProps {
  agentId: string;
  pulse: { data: AgentPulse | undefined; loading: boolean; error: Error | null };
  sessions: readonly SessionEntry[];
  /** The selected intention; null selects the first. */
  intentionId: string | null;
  onSelectIntention: (intentionId: string) => void;
  onOpenSession: (sessionKey: string) => void;
  onOpenRun: (runId: string) => void;
}

/** Pulse: the agent-level settings and each intention's definition. */
export function PulseSection({
  agentId,
  pulse,
  sessions,
  intentionId,
  onSelectIntention,
  onOpenSession,
  onOpenRun,
}: PulseSectionProps) {
  return (
    <QueryState state={pulse}>
      {(data) => (
        <div className="agent-page">
          {data.error !== null ? (
            <div className="schedule-alert" role="alert">
              <PulseParseErrorNotice agentId={agentId} error={data.error} />
            </div>
          ) : (
            <dl className="agent-kv">
              <div className="agent-kv-row">
                <dt>Status</dt>
                <dd>
                  <OutcomeLabel tone={data.enabled ? "success" : "idle"}>{data.enabled ? "On" : "Off"}</OutcomeLabel>
                </dd>
              </div>
              <div className="agent-kv-row">
                <dt>Timezone</dt>
                <dd>{data.timezone}</dd>
              </div>
              <div className="agent-kv-row">
                <dt>Default destination</dt>
                <dd>
                  {data.default_delivery
                    ? `${channelLabel(data.default_delivery.channel)} · ${data.default_delivery.external_chat_id}`
                    : "The latest conversation"}
                </dd>
              </div>
            </dl>
          )}
          <Intentions
            pulse={data}
            sessions={sessions}
            intentionId={intentionId}
            onSelectIntention={onSelectIntention}
            onOpenSession={onOpenSession}
            onOpenRun={onOpenRun}
          />
        </div>
      )}
    </QueryState>
  );
}

function Intentions({
  pulse,
  sessions,
  intentionId,
  onSelectIntention,
  onOpenSession,
  onOpenRun,
}: Omit<PulseSectionProps, "agentId" | "pulse"> & { pulse: AgentPulse }) {
  if (pulse.error !== null) return null;
  if (pulse.intentions.length === 0) {
    return (
      <EmptyState
        icon={PULSE_ICON}
        title="No intentions"
        description="Ask the agent in chat to check in on something at a set time."
      />
    );
  }
  // No selection means the first intention; a selection that vanished from
  // PULSE.yaml is reported instead of silently showing another intention.
  const active =
    intentionId === null
      ? pulse.intentions[0]
      : pulse.intentions.find((intention) => intention.id === intentionId);
  return (
    <div className="skills-layout">
      <ul className="row-list" aria-label="Intentions">
        {pulse.intentions.map((intention) => {
          const on = pulse.enabled === true && intention.enabled;
          const current = intention.id === active?.id;
          return (
            <li key={intention.id}>
              <button
                type="button"
                className={`list-row skill-row ${current ? "active" : ""}`}
                data-inactive={!on || undefined}
                aria-current={current ? "true" : undefined}
                onClick={() => onSelectIntention(intention.id)}
              >
                <span className="skill-row-name">
                  {intention.id}
                  {!on && <span className="skill-row-source">Off</span>}
                </span>
                <span className="skill-row-description">
                  {describeSchedule(intention.schedule)}
                  {on && ` · ${describeNextDueInList(intention.next)}`}
                </span>
              </button>
            </li>
          );
        })}
      </ul>
      {active !== undefined ? (
        <IntentionDetail
          key={active.id}
          intention={active}
          pulse={pulse}
          sessions={sessions}
          onOpenSession={onOpenSession}
          onOpenRun={onOpenRun}
        />
      ) : (
        <section className="skill-detail" aria-label="Intention not found">
          <p className="field-warning">The selected intention is no longer in PULSE.yaml.</p>
          <p className="field-note">Choose an intention from the list.</p>
        </section>
      )}
    </div>
  );
}

const ORIGIN_NOTES = {
  intention: null,
  default: "the agent's default destination",
  latest: "the agent's latest conversation",
} as const;

function IntentionDetail({
  intention,
  pulse,
  sessions,
  onOpenSession,
  onOpenRun,
}: {
  intention: PulseIntention;
  pulse: AgentPulse;
  sessions: readonly SessionEntry[];
  onOpenSession: (sessionKey: string) => void;
  onOpenRun: (runId: string) => void;
}) {
  const on = pulse.enabled === true && intention.enabled;
  const delivery = describeDelivery(intention, pulse.default_delivery, sessions);
  const { sessionKey } = delivery;
  const origin = ORIGIN_NOTES[delivery.origin];

  return (
    <section className="skill-detail" aria-label={intention.id}>
      <header className="run-detail-head">
        <h2 className="run-detail-title section-heading">{intention.id}</h2>
        <MetaLine
          items={[
            <OutcomeLabel key="state" tone={on ? "success" : "idle"}>
              {on ? "Active" : pulse.enabled === false ? "Off (Pulse is off)" : "Off"}
            </OutcomeLabel>,
          ]}
        />
      </header>
      <dl className="agent-kv">
        <div className="agent-kv-row">
          <dt>When</dt>
          <dd>
            {describeSchedule(intention.schedule)} ({pulse.timezone})
          </dd>
        </div>
        <div className="agent-kv-row">
          <dt>Next</dt>
          <dd>{on ? describeNextDue(intention.next) : "Does not fire while off"}</dd>
        </div>
        <div className="agent-kv-row">
          <dt>Sends to</dt>
          <dd>
            {delivery.label}
            {origin && <span className="field-note"> — {origin}</span>}
            {sessionKey !== null ? (
              <>
                {" "}
                <TextLink onClick={() => onOpenSession(sessionKey)}>
                  Open in Chat
                </TextLink>
              </>
            ) : on ? (
              <p className="field-warning">
                {delivery.origin === "latest"
                  ? "There is no conversation to send to yet, so firings are skipped."
                  : "No conversation matches this destination, so firings are skipped."}
              </p>
            ) : (
              <p className="field-note">This destination will be resolved when it is active again.</p>
            )}
          </dd>
        </div>
      </dl>
      <DocumentCard eyebrow="Attention" path={`PULSE.yaml · ${intention.id}`} content={intention.attention} />
      <section className="run-detail-section" aria-label="Recent firings">
        <h3 className="card-title">Recent firings</h3>
        {intention.recent_runs.length === 0 ? (
          <p className="field-note">No firings recorded yet.</p>
        ) : (
          <ul className="row-list">
            {intention.recent_runs.map((run) => (
              <li key={run.id}>
                <button type="button" className="list-row pulse-recent-row" onClick={() => onOpenRun(run.id)}>
                  <StatusDot tone={pulseTone(run.status)} />
                  <span>
                    <OutcomeLabel tone={pulseTone(run.status)}>{pulseOutcomeLabel(run)}</OutcomeLabel>
                  </span>
                  <time dateTime={run.started_at} title={formatRunTime(run.started_at)}>
                    {formatRelativeTime(run.started_at)}
                  </time>
                  <span className="pulse-recent-arrow" aria-hidden="true">
                    ↗
                  </span>
                </button>
              </li>
            ))}
          </ul>
        )}
      </section>
    </section>
  );
}
