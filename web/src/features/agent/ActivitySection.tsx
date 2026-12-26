import type { RunRef } from "../../app/router";
import type { AgentPulse, SessionEntry, SleepOutlook, SleepRun } from "../../shared/api/types";
import { IconButton } from "../../shared/ui/Button";
import { CLOSE_ICON } from "../../shared/ui/icons";
import { LaneGlyph, ProblemsBanner } from "./parts";
import { PulseRunBody } from "./PulseRunBody";
import { SleepRunBody } from "./SleepRunBody";
import { Timeline } from "./Timeline";

export interface ActivitySectionProps {
  agentId: string;
  authToken: string;
  pulse: AgentPulse | undefined;
  outlook: SleepOutlook | undefined;
  lastSleep: SleepRun | undefined;
  sessions: readonly SessionEntry[];
  /** The run open beside the timeline. */
  run: RunRef | null;
  onOpenRun: (run: RunRef | null) => void;
  onOpenSession: (sessionKey: string) => void;
  /** Opens an intention in the Pulse section, where it is set up. */
  onOpenIntention: (intentionId: string) => void;
  /** Opens Memory, where Next sleep is shown. */
  onOpenSleep: () => void;
}

/** Activity: problems, what comes next, and what happened, with a run open beside them. */
export function ActivitySection({
  agentId,
  authToken,
  pulse,
  outlook,
  lastSleep,
  sessions,
  run,
  onOpenRun,
  onOpenSession,
  onOpenIntention,
  onOpenSleep,
}: ActivitySectionProps) {
  return (
    <div className="schedule-panel" data-detail={run !== null || undefined}>
      <div className="schedule-main">
        <div className="schedule-column">
          <header className="screen-header">
            <div className="screen-header-text">
              <h1 className="panel-title">Activity</h1>
              <p className="panel-description">What this agent does on its own: what comes next, and what happened.</p>
            </div>
          </header>
          <ProblemsBanner agentId={agentId} pulse={pulse} lastSleep={lastSleep} onOpenRun={onOpenRun} />
          <Timeline
            key={agentId}
            agentId={agentId}
            authToken={authToken}
            pulse={pulse}
            outlook={outlook}
            sessions={sessions}
            openRun={run}
            onOpenRun={onOpenRun}
            onOpenIntention={onOpenIntention}
            onOpenSleep={onOpenSleep}
          />
        </div>
      </div>
      {run !== null && (
        <RunDetail
          key={`${run.kind}:${run.id}`}
          run={run}
          authToken={authToken}
          sessions={sessions}
          pulse={pulse}
          onClose={() => onOpenRun(null)}
          onOpenSession={onOpenSession}
          onOpenIntention={onOpenIntention}
        />
      )}
    </div>
  );
}

function RunDetail({
  run,
  authToken,
  sessions,
  pulse,
  onClose,
  onOpenSession,
  onOpenIntention,
}: {
  run: RunRef;
  authToken: string;
  sessions: readonly SessionEntry[];
  pulse: AgentPulse | undefined;
  onClose: () => void;
  onOpenSession: (sessionKey: string) => void;
  onOpenIntention: (intentionId: string) => void;
}) {
  const label = run.kind === "pulse" ? "Pulse run" : "Sleep run";
  return (
    <aside className="run-detail" aria-label={label}>
      <div className="run-detail-bar">
        <span className="card-title lane-title" data-lane={run.kind}>
          <LaneGlyph kind={run.kind} />
          {label}
        </span>
        <IconButton aria-label="Close" onClick={onClose}>
          {CLOSE_ICON}
        </IconButton>
      </div>
      <div className="run-detail-body">
        {run.kind === "pulse" ? (
          <PulseRunBody
            runId={run.id}
            authToken={authToken}
            sessions={sessions}
            pulse={pulse}
            onOpenSession={onOpenSession}
            onOpenIntention={onOpenIntention}
          />
        ) : (
          <SleepRunBody runId={run.id} authToken={authToken} />
        )}
      </div>
    </aside>
  );
}
