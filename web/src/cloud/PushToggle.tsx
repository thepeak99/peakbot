// Mobile Cloud pane push control (Android native push). Hidden wherever
// push.ts is unavailable; shows the native enabled state and toggles it via
// the two app commands. No token ever reaches this component.

import { useEffect, useState } from "react";
import { getPushStatus, setPushEnabled, type PushStatus } from "../push";

const SWITCH =
  "relative inline-flex h-6 w-11 items-center rounded-full border border-zinc-600 transition-colors disabled:opacity-50";

export function PushToggle() {
  const [status, setStatus] = useState<PushStatus | null | undefined>(undefined);

  useEffect(() => {
    let alive = true;
    void getPushStatus().then((next) => {
      if (alive) setStatus(next);
    });
    return () => {
      alive = false;
    };
  }, []);

  if (status === undefined || status === null) return null;

  async function toggle(): Promise<void> {
    if (!status) return;
    const result = await setPushEnabled(!status.enabled);
    if (result) setStatus(result);
  }

  return (
    <div className="mt-4 flex flex-wrap items-center gap-2 text-sm">
      <button
        type="button"
        role="switch"
        aria-checked={status.enabled}
        aria-label="Push notifications"
        className={SWITCH}
        onClick={() => void toggle()}
      >
        <span
          className={`inline-block h-4 w-4 rounded-full bg-zinc-100 transition-transform ${
            status.enabled ? "translate-x-6" : "translate-x-1"
          }`}
        />
      </button>
      <span>Push notifications</span>
      {status.permission === "denied" && (
        <p className="w-full text-xs text-amber-400">
          Push permission is denied in system settings.
        </p>
      )}
    </div>
  );
}
