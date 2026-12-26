import type { ComponentProps } from "react";

import { classNames } from "../lib/classNames";

/** `sm` fits toolbars and list rows; forms use the default. */
type ControlSize = "sm" | "md";

export interface InputProps extends Omit<ComponentProps<"input">, "size"> {
  size?: ControlSize;
}

export function Input({ size = "md", className, ...rest }: InputProps) {
  return (
    <input className={classNames("input", size === "sm" && "input-sm", className)} {...rest} />
  );
}

export function Textarea({ className, ...rest }: ComponentProps<"textarea">) {
  return <textarea className={classNames("input", className)} {...rest} />;
}

export interface SelectProps extends Omit<ComponentProps<"select">, "size"> {
  size?: ControlSize;
}

/** `className` goes to the wrapper, which is what a layout positions. */
export function Select({ size = "md", className, children, ...rest }: SelectProps) {
  return (
    <span className={classNames("select", className)}>
      <select className={classNames("input", size === "sm" && "input-sm")} {...rest}>
        {children}
      </select>
      <svg
        className="select-chevron"
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        strokeWidth="2"
        strokeLinecap="round"
        strokeLinejoin="round"
        aria-hidden="true"
      >
        <path d="m6 9 6 6 6-6" />
      </svg>
    </span>
  );
}

export function Checkbox({ className, ...rest }: Omit<ComponentProps<"input">, "type">) {
  return <input type="checkbox" className={classNames("checkbox", className)} {...rest} />;
}

export function Radio({ className, ...rest }: Omit<ComponentProps<"input">, "type">) {
  return <input type="radio" className={classNames("radio", className)} {...rest} />;
}

export function Range({ className, ...rest }: Omit<ComponentProps<"input">, "type">) {
  return <input type="range" className={classNames("range", className)} {...rest} />;
}
