import type { SleepOutlook } from "../../shared/api/types";
import { QueryState } from "../../shared/ui/QueryState";
import { sleepWillRun } from "./outlook";
import { LaneGlyph, OutcomeLabel } from "./parts";
import { formatUpcomingTime } from "./scheduleFormat";

export interface NextSleepCardProps {
  outlook: { data: SleepOutlook | undefined; loading: boolean; error: Error | null };
  onOpenActivity: () => void;
}

function nextCheck(outlook: SleepOutlook): string {
  if (!outlook.scheduler_enabled) return "Scheduled sleep is off; it runs only when started by hand.";
  if (!outlook.targeted || outlook.next_check_at === null) {
    return "This agent is not included in scheduled sleep.";
  }
  return formatUpcomingTime(outlook.next_check_at);
}

/** Compact Sleep status placed above Memory files so pending input and output stay together. */
export function NextSleepCard({ outlook, onOpenActivity }: NextSleepCardProps) {
  return (
    <section className="agent-card next-sleep-card" data-lane="sleep" aria-labelledby="next-sleep-title">
      <div className="agent-card-head">
        <h2 id="next-sleep-title" className="run-section-title next-sleep-heading">
          <LaneGlyph kind="sleep" />
          Next sleep
        </h2>
        <button type="button" className="text-link" onClick={onOpenActivity}>
          View sleep runs
        </button>
      </div>
      <QueryState state={outlook}>
        {(data) => {
          const willRun = sleepWillRun(data);
          const scheduled = data.scheduler_enabled && data.targeted && data.next_check_at !== null;
          const decision = scheduled
            ? willRun
              ? "Expected to run"
              : "Likely to skip"
            : willRun
              ? "Manual run would proceed"
              : "Manual run would skip";
          return (
            <dl className="agent-kv">
              <div className="agent-kv-row">
                <dt>Next check</dt>
                <dd>{nextCheck(data)}</dd>
              </div>
              <div className="agent-kv-row">
                <dt>Decision</dt>
                <dd>
                  <OutcomeLabel tone={willRun ? "success" : "idle"}>{decision}</OutcomeLabel>
                  <div
                    className="meter"
                    role="meter"
                    aria-label="New messages"
                    aria-valuemin={0}
                    aria-valuemax={data.threshold + 1}
                    aria-valuenow={Math.min(data.pending_messages, data.threshold + 1)}
                  >
                    <span
                      data-enough={willRun || undefined}
                      style={{ width: `${Math.min(data.pending_messages / (data.threshold + 1), 1) * 100}%` }}
                    />
                  </div>
                  <p className="field-note">
                    {data.pending_messages} new messages so far; {scheduled ? "it runs" : "a manual run proceeds"} when
                    there are more than {data.threshold}.
                  </p>
                </dd>
              </div>
            </dl>
          );
        }}
      </QueryState>
    </section>
  );
}
