import type { ReactNode } from "react";

import type { RunRef } from "../../app/router";
import type { AgentPulse, SleepRun } from "../../shared/api/types";
import { TextLink } from "../../shared/ui/Button";
import { MOON_ICON, PULSE_ICON } from "../../shared/ui/icons";
import { StatusDot, type StatusTone } from "../../shared/ui/StatusDot";
import { pulseTone, statusTone } from "./runStatus";
import { formatRunTime } from "./scheduleFormat";
import { latestProblems, type Problem } from "./timeline";

/** Pulse and Sleep are distinct mechanisms, each with its own glyph and color. */
export function LaneGlyph({ kind }: { kind: RunRef["kind"] }) {
  return (
    <span className="lane-glyph" data-lane={kind} aria-hidden="true">
      {kind === "pulse" ? PULSE_ICON : MOON_ICON}
    </span>
  );
}

/** A run's outcome as a colored label. */
export function OutcomeLabel({ tone, children }: { tone: StatusTone; children: string }) {
  return (
    <span className="outcome" data-tone={tone}>
      {children}
    </span>
  );
}

/** Joins meta items with a separator, skipping empty ones. */
export function MetaLine({ items }: { items: (ReactNode | null | false)[] }) {
  const shown = items.filter((item): item is ReactNode => item !== null && item !== false);
  return (
    <p className="row-meta">
      {shown.flatMap((item, index) =>
        index === 0 ? [item] : [<span key={`sep-${index}`} className="row-meta-sep">·</span>, item],
      )}
    </p>
  );
}

function problemText(problem: Problem): string {
  if (problem.run.kind === "sleep") {
    return problem.status === "failed" ? "failed on its last run" : "partly failed on its last run";
  }
  return problem.status === "failed" ? "failed on its last firing" : "could not deliver its last notification";
}

/** Shared alert body when an agent's PULSE.yaml cannot be parsed. */
export function PulseParseErrorNotice({ agentId, error }: { agentId: string; error: string }) {
  return (
    <div className="schedule-alert-item">
      <p>
        <code>agents/{agentId}/PULSE.yaml</code> could not be read, so no intention fires until it is fixed.
      </p>
      <pre className="row-error danger">{error}</pre>
    </div>
  );
}

/** Intentions and Sleep whose latest run went wrong, and a PULSE.yaml that does not parse. */
export function ProblemsBanner({
  agentId,
  pulse,
  lastSleep,
  onOpenRun,
}: {
  agentId: string;
  pulse: AgentPulse | undefined;
  lastSleep: SleepRun | undefined;
  onOpenRun: (run: RunRef) => void;
}) {
  const problems = latestProblems(pulse, lastSleep);
  const parseError = pulse?.error ?? null;
  if (problems.length === 0 && parseError === null) return null;

  return (
    <div className="schedule-alert" role="alert">
      {parseError !== null && <PulseParseErrorNotice agentId={agentId} error={parseError} />}
      {problems.length > 0 && (
        <ul className="schedule-alert-list">
          {problems.map((problem) => (
            <li key={`${problem.run.kind}:${problem.run.id}`} className="schedule-alert-item">
              <StatusDot tone={problem.run.kind === "pulse" ? pulseTone(problem.status) : statusTone(problem.status)} />
              <span>
                <strong>{problem.intentionId ?? "Sleep"}</strong>{" "}
                {problemText(problem)}
                <span className="schedule-alert-time"> · {formatRunTime(problem.startedAt)}</span>
              </span>
              <TextLink onClick={() => onOpenRun(problem.run)}>
                View
              </TextLink>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
