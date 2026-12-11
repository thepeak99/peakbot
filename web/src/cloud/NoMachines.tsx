// P5 — the zero-local zero-cloud empty state (design §4).
// Shown when noLocal is true and there are no cloud targets.
//
// The copy follows the cloud snapshot and the targets settle (both owned by
// the caller — no second state source): a CONNECTING cloud has no devices
// YET, and an unreachable settle means the machines exist but none answered
// — the no-machines copy would be a lie for both.

import type { JSX } from "react";
import { COPY } from "./copy";
import { openCloudSettings } from "./openCloud";

interface NoMachinesProps {
  /** The cloud snapshot's state (`null` = none yet). `"connecting"` renders
   * the reconnecting copy instead of the empty-state copy. */
  cloudState?: string | null;
  /** Every eligible peer's fetch failed (the outage): the devices exist but
   * none answered. */
  unreachable?: boolean;
}

export function NoMachines({
  cloudState = null,
  unreachable = false,
}: NoMachinesProps): JSX.Element {
  const copy =
    cloudState === "connecting"
      ? COPY.empty.connecting
      : unreachable
        ? COPY.empty.unavailable
        : COPY.empty.noMachines;
  return (
    <div className="no-machines">
      <p>{copy}</p>
      <button onClick={openCloudSettings}>{COPY.btn.openCloudSettings}</button>
    </div>
  );
}