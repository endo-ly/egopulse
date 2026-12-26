import { channelLabel } from "../../shared/lib/format";
import { useMenu } from "../../shared/hooks/useMenu";
import { Button } from "../../shared/ui/Button";
import { CHECK_ICON, FILTER_ICON } from "../../shared/ui/icons";

export interface ChannelFilterProps {
  /** Channels that have sessions to show. */
  channels: string[];
  /** The only channel shown; null shows all of them. */
  value: string | null;
  onChange: (channel: string | null) => void;
}

/** Narrows the session list to one channel, and names it while it does. */
export function ChannelFilter({ channels, value, onChange }: ChannelFilterProps) {
  const menu = useMenu();
  const label = value === null ? "All channels" : channelLabel(value);

  return (
    <div className="sessions-filter" ref={menu.rootRef}>
      <Button
        ref={menu.triggerRef}
        variant="ghost"
        size="sm"
        className={value === null ? undefined : "sessions-filter-active"}
        aria-label={`Filter by channel: ${label}`}
        aria-haspopup="menu"
        aria-expanded={menu.open}
        title="Filter by channel"
        onClick={menu.toggle}
      >
        {FILTER_ICON}
        {value !== null && label}
      </Button>
      {menu.open && (
        <div
          ref={menu.menuRef}
          className="menu sessions-filter-menu"
          role="menu"
          aria-label="Channel"
          onKeyDown={menu.onKeyDown}
        >
          {[null, ...channels].map((channel) => (
            <button
              key={channel ?? "all"}
              type="button"
              role="menuitemradio"
              aria-checked={channel === value}
              onClick={() => {
                onChange(channel);
                menu.close();
              }}
            >
              <span className="sessions-filter-name">
                {channel === null ? "All channels" : channelLabel(channel)}
              </span>
              {channel === value && CHECK_ICON}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
