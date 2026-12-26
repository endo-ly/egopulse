import type { ReactNode } from "react";

import { classNames } from "../lib/classNames";

export interface StatTileProps {
  label: string;
  value: ReactNode;
  hint?: string;
  tone?: "warning" | "danger";
}

/** One headline number. Goes inside a `<dl>`. */
export function StatTile({ label, value, hint, tone }: StatTileProps) {
  return (
    <div className={classNames("card stat", tone && `tone-${tone}`)}>
      <dt className="eyebrow">{label}</dt>
      <dd className="stat-value">{value}</dd>
      {hint && <dd className="stat-hint">{hint}</dd>}
    </div>
  );
}
