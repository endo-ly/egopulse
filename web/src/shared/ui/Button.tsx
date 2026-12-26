import type { ComponentProps } from "react";

import { classNames } from "../lib/classNames";

export type ButtonVariant = "primary" | "secondary" | "ghost" | "danger";

export interface ButtonProps extends ComponentProps<"button"> {
  variant?: ButtonVariant;
  size?: "sm" | "md";
  busy?: boolean;
}

export function Button({
  variant = "secondary",
  size = "md",
  busy = false,
  disabled,
  type = "button",
  className,
  children,
  ...rest
}: ButtonProps) {
  return (
    <button
      type={type}
      className={classNames("btn", `btn-${variant}`, size === "sm" && "btn-sm", className)}
      disabled={disabled || busy}
      aria-busy={busy || undefined}
      {...rest}
    >
      {busy && <span className="spinner spinner-sm" aria-hidden="true" />}
      {children}
    </button>
  );
}

export interface IconButtonProps extends ComponentProps<"button"> {
  /** An icon says nothing to a screen reader, so the name is required. */
  "aria-label": string;
  size?: "xs" | "sm" | "md";
}

export function IconButton({
  size = "sm",
  type = "button",
  className,
  ...rest
}: IconButtonProps) {
  return (
    <button
      type={type}
      className={classNames("icon-btn", size !== "sm" && `icon-btn-${size}`, className)}
      {...rest}
    />
  );
}

/** A button that reads as a link: it moves the user somewhere in the app. */
export function TextLink({ type = "button", className, ...rest }: ComponentProps<"button">) {
  return <button type={type} className={classNames("text-link", className)} {...rest} />;
}
