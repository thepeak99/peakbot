// One write in flight per key; while busy, the newest pending argument
// replaces the older pending one — and the replaced callers settle with the
// newest run's outcome, so EVERY caller's promise settles. A rejection never
// wedges the key: the next enqueue runs again.

interface Settler {
  resolve: () => void;
  reject: (error: unknown) => void;
}

/**
 * Wrap an async `write` so concurrent calls coalesce: at most one write runs;
 * enqueues while busy replace the pending argument (newest wins) and their
 * callers join the pending run's settlement. Calls made while idle run
 * immediately.
 */
export function createNewestWins<T>(
  write: (value: T) => Promise<void>,
): (value: T) => Promise<void> {
  let busy = false;
  let pending: { value: T; settlers: Settler[] } | null = null;

  const start = (value: T, settlers: Settler[]): void => {
    busy = true;
    void (async () => {
      let failure: { error: unknown } | null = null;
      try {
        await write(value);
      } catch (error) {
        failure = { error };
      }
      for (const settler of settlers) {
        if (failure) settler.reject(failure.error);
        else settler.resolve();
      }
      const next = pending;
      pending = null;
      if (next) start(next.value, next.settlers);
      else busy = false;
    })();
  };

  return (value: T): Promise<void> =>
    new Promise<void>((resolve, reject) => {
      const settler: Settler = { resolve, reject };
      if (!busy && !pending) {
        start(value, [settler]);
      } else if (pending) {
        // Newest replaces the older pending argument; the replaced caller's
        // promise settles with the newest run's outcome.
        pending.settlers.push(settler);
        pending.value = value;
      } else {
        // A write is in flight with nothing pending yet: hold for its
        // completion, which picks this up.
        pending = { value, settlers: [settler] };
      }
    });
}