// Diagnostics (C9): ONE structured console call per event, no analytics.
// The visible UI carries only generic copy — everything actionable
// (names, messages, stacks, cursors, routes) lives here, in the logs.
//
// Rules the call sites honour: contexts stay FLAT scalars (no AppState,
// no messages, no URLs — a URL can carry the token); never log message
// bodies or cursor timestamps; serialize caught errors with
// `errorFields` so name/message/stack survive without nesting.

export type DiagLevel = "debug" | "info" | "warn" | "error";

/** Flat scalar context values only — objects/arrays would defeat the
 * single-line structured log and can smuggle bodies/tokens in. */
export type DiagContext = Record<string, string | number | boolean | null>;

/** Emit one structured console call: `console[level](event, context)`.
 * The level→method mapping is resolved at call time so test sinks that
 * replace console methods are honoured. */
export function diag(level: DiagLevel, event: string, context?: DiagContext): void {
  if (context === undefined) console[level](event);
  else console[level](event, context);
}

/** Flatten a caught value into scalar fields — an Error's name/message
 * (and stack when available) survive as separate keys, never nested. */
export function errorFields(err: unknown): DiagContext {
  if (err instanceof Error) {
    return {
      errName: err.name,
      errMessage: err.message,
      errStack: err.stack ?? null,
    };
  }
  return { errName: null, errMessage: String(err), errStack: null };
}