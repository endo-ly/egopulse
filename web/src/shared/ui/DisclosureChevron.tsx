import { CHEVRON_RIGHT_ICON } from "./icons";

/** Placed directly inside a button with `aria-expanded`, which turns it. */
export function DisclosureChevron() {
  return <span className="disclosure-chevron">{CHEVRON_RIGHT_ICON}</span>;
}
