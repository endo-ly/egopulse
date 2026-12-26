import type { StatusTone } from "../shared/ui/StatusDot";

export type HealthStatus = "ok" | "degraded" | "down";

export function healthTone(status: HealthStatus): StatusTone {
  switch (status) {
    case "ok":
      return "success";
    case "down":
      return "error";
    case "degraded":
      return "warning";
  }
}

export function healthLabel(status: HealthStatus): string {
  switch (status) {
    case "ok":
      return "Connected";
    case "down":
      return "Offline";
    case "degraded":
      return "Reconnecting";
  }
}
