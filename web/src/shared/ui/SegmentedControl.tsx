import type { ReactNode } from "react";

import { classNames } from "../lib/classNames";

export interface SegmentedControlProps<T extends string | number> {
  /** Names the choice for assistive technology. */
  label: string;
  value: T;
  options: readonly { value: T; label: ReactNode }[];
  onChange: (value: T) => void;
  size?: "sm" | "md";
}

/** Picks one of a few options that are all visible at once. */
export function SegmentedControl<T extends string | number>({
  label,
  value,
  options,
  onChange,
  size = "md",
}: SegmentedControlProps<T>) {
  return (
    <div
      className={classNames("segmented", size === "sm" && "segmented-sm")}
      role="group"
      aria-label={label}
    >
      {options.map((option) => (
        <button
          key={option.value}
          type="button"
          aria-pressed={option.value === value}
          onClick={() => onChange(option.value)}
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}
