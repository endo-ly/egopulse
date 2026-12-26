import { IconButton } from "../../shared/ui/Button";
import { MENU_ICON } from "../../shared/ui/icons";
import { StatusDot } from "../../shared/ui/StatusDot";
import { healthLabel, healthTone, type HealthStatus } from "../runtimeStatus";

export interface MobileMenuButtonProps {
  onOpen: () => void;
  sidebarOpen: boolean;
  healthStatus: HealthStatus;
}

/** Floating button that opens the sidebar on mobile and flags connection problems. */
export function MobileMenuButton({ onOpen, sidebarOpen, healthStatus }: MobileMenuButtonProps) {
  const unhealthy = healthStatus !== "ok";
  return (
    <IconButton
      size="md"
      className="mobile-menu-btn"
      aria-label={unhealthy ? `Open sidebar (${healthLabel(healthStatus)})` : "Open sidebar"}
      aria-expanded={sidebarOpen}
      onClick={onOpen}
    >
      {MENU_ICON}
      {unhealthy && <StatusDot tone={healthTone(healthStatus)} className="mobile-menu-dot" />}
    </IconButton>
  );
}
