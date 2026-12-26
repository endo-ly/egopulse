import { useSyncExternalStore } from "react";

import type { PushState } from "./controller";
import { pushController } from "./instance";

export function usePushState(): PushState {
  return useSyncExternalStore(pushController.subscribe, pushController.getState);
}
