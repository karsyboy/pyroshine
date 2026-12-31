import type { Overview, UpdateStatus } from "../api/types";

/** The update to tell the operator about, unless they do not want to be reminded of it. */
export function waitingUpdate({ update }: Pick<Overview, "update">): UpdateStatus | null {
  return update?.update_available && !update.dismissed ? update : null;
}
