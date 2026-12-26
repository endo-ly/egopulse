import { classNames } from "../lib/classNames";

export interface AgentAvatarProps {
  /** The agent's name; its first letter stands in for a missing image. */
  name: string;
  url: string | undefined;
  /** `sm` fits list rows, `md` messages, `lg` the agent's own page. */
  size: "sm" | "md" | "lg";
}

/** Decorative: the agent's name is always written next to it. */
export function AgentAvatar({ name, url, size }: AgentAvatarProps) {
  return (
    <span className={classNames("avatar", `avatar-${size}`)} aria-hidden="true">
      {url ? <img src={url} alt="" /> : (name[0] ?? "?").toUpperCase()}
    </span>
  );
}
