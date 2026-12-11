// IndexedDB shared conversation cache (design §2, §4, §7).
// ONE database for ALL conversation cache data. Per-origin list snapshots,
// per-conversation opened content, origin metadata for revocation cleanup.
// Best-effort: cache unavailable/quota/corrupt → cache miss, never crash.

import type { ConversationSummary } from "./state";
import { makeContentCacheKey } from "./conversationMerge";
import { createNewestWins } from "./newestWins";
import { diag, errorFields } from "./diag";

// The coalescing writer is part of this module's public surface (tests and
// any future writer import it from here, next to the cache it serves).
export { createNewestWins };

export interface CacheRow extends ConversationSummary {
  machine?: string | null;
}

export interface CacheLimits {
  maxEntries: number;
  maxTotalBytes: number;
  maxEntryBytes: number;
}

export const DEFAULT_CACHE_LIMITS: CacheLimits = {
  maxEntries: 20,
  maxTotalBytes: 24 * 1024 * 1024,
  maxEntryBytes: 8 * 1024 * 1024,
};

export interface CachedContent {
  state: Record<string, unknown>;
  origin: string | null;
}

const DB_NAME = "peakbot-conversation-cache";
const DB_VERSION = 1;
const ORIGIN_LIST_STORE = "origin_lists";
const CONTENT_STORE = "content";
// Roster metadata (the last authenticated cloud device list) lives in the SAME
// database as conversation data — never localStorage (design §7). It gets its
// own store so list reads (`listOrigins`) and content eviction never see it.
const META_STORE = "meta";
const ROSTER_KEY = "authenticated_roster";

/** Last authenticated cloud roster entry — stable device id + display name.
 * Metadata only; never conversation rows. */
export interface AuthenticatedRosterEntry {
  id: string;
  name: string;
}

interface ContentRow {
  key: string;
  state: unknown;
  origin: string | null;
  ts: number;
  /** Serialized size of `state`; written from the next version on. Legacy
   * rows may lack it — `rowBytes` derives it from the state. */
  bytes?: number;
}

/** Serialized size of a stored row; legacy rows (no `bytes`) derive it. */
function rowBytes(row: ContentRow): number {
  return typeof row.bytes === "number" ? row.bytes : JSON.stringify(row.state).length;
}

/** One queued opened-content write (post size-check, pre-transaction). */
interface SaveRequest {
  state: unknown;
  origin: string | null;
  bytes: number;
  now: number;
}

export interface ConversationCache {
  saveOriginList(origin: string, rows: CacheRow[]): Promise<void>;
  getOriginList(origin: string): Promise<CacheRow[] | null>;
  listOrigins(): Promise<string[]>;
  clearOrigin(origin: string): Promise<void>;
  saveAuthenticatedRoster(roster: AuthenticatedRosterEntry[]): Promise<void>;
  getAuthenticatedRoster(): Promise<AuthenticatedRosterEntry[] | null>;
  saveOpenedContent(
    profileRoute: string,
    convoId: string,
    origin: string | null,
    state: unknown,
    options?: { now?: number },
  ): Promise<void>;
  /** Read a conversation snapshot. `profileRoute` is the key component, so a
   * `null` (no profile route) probe is allowed on the read side — writes are
   * still restricted to `string`, so local content is never cached. */
  getOpenedContent(
    profileRoute: string | null,
    convoId: string,
  ): Promise<CachedContent | null>;
  clearOriginContent(origin: string): Promise<void>;
  purgeOrigin(origin: string): Promise<void>;
  purgeCloud(): Promise<void>;
  close(): Promise<void>;
}

function reqPromise<T>(req: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
}

function txPromise(tx: IDBTransaction): Promise<void> {
  return new Promise((resolve) => {
    tx.oncomplete = () => resolve();
    tx.onerror = () => resolve();
  });
}

export async function createConversationCache(
  limits: Partial<CacheLimits> = {},
): Promise<ConversationCache> {
  const effectiveLimits: CacheLimits = {
    ...DEFAULT_CACHE_LIMITS,
    ...limits,
  };

  let db: IDBDatabase | null = null;
  let dbAvailable = false;
  let dbFailed = false;

  async function openDb(): Promise<void> {
    if (dbFailed || db) return;
    try {
      const indexedDB = globalThis.indexedDB;
      if (!indexedDB) {
        dbFailed = true;
        return;
      }
      const req = indexedDB.open(DB_NAME, DB_VERSION);
      req.onupgradeneeded = () => {
        const d = req.result;
        if (!d.objectStoreNames.contains(ORIGIN_LIST_STORE)) {
          d.createObjectStore(ORIGIN_LIST_STORE);
        }
        if (!d.objectStoreNames.contains(CONTENT_STORE)) {
          const store = d.createObjectStore(CONTENT_STORE, { keyPath: "key" });
          store.createIndex("origin", "origin", { unique: false });
        }
        if (!d.objectStoreNames.contains(META_STORE)) {
          d.createObjectStore(META_STORE);
        }
      };
      db = await reqPromise(req);
      dbAvailable = true;
    } catch (err) {
      dbFailed = true;
      diag("warn", "cache.open_failed", errorFields(err));
    }
  }

  async function saveOriginList(origin: string, rows: CacheRow[]): Promise<void> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return;
    try {
      const tx = db.transaction(ORIGIN_LIST_STORE, "readwrite");
      tx.objectStore(ORIGIN_LIST_STORE).put(JSON.stringify(rows), origin);
      await txPromise(tx);
    } catch (err) {
      diag("warn", "cache.write_failed", { origin, ...errorFields(err) });
    }
  }

  async function getOriginList(origin: string): Promise<CacheRow[] | null> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return null;
    try {
      const tx = db.transaction(ORIGIN_LIST_STORE, "readonly");
      const req = tx.objectStore(ORIGIN_LIST_STORE).get(origin);
      const result = await reqPromise(req);
      if (result === undefined) return null;
      return JSON.parse(result);
    } catch (err) {
      diag("warn", "cache.read_failed", { origin, ...errorFields(err) });
      return null;
    }
  }

  async function listOrigins(): Promise<string[]> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return [];
    try {
      const tx = db.transaction(ORIGIN_LIST_STORE, "readonly");
      const keys = await reqPromise(tx.objectStore(ORIGIN_LIST_STORE).getAllKeys());
      return keys.filter((k): k is string => typeof k === "string");
    } catch {
      return [];
    }
  }

  async function clearOrigin(origin: string): Promise<void> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return;
    try {
      const tx = db.transaction(ORIGIN_LIST_STORE, "readwrite");
      tx.objectStore(ORIGIN_LIST_STORE).delete(origin);
      await txPromise(tx);
    } catch {
      // best-effort
    }
  }

  // ─── authenticated roster (cloud device metadata, persisted in IDB) ──

  async function saveAuthenticatedRoster(roster: AuthenticatedRosterEntry[]): Promise<void> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return;
    try {
      const tx = db.transaction(META_STORE, "readwrite");
      tx.objectStore(META_STORE).put(JSON.stringify(roster), ROSTER_KEY);
      await txPromise(tx);
    } catch {
      // best-effort
    }
  }

  async function getAuthenticatedRoster(): Promise<AuthenticatedRosterEntry[] | null> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return null;
    try {
      const tx = db.transaction(META_STORE, "readonly");
      const raw = await reqPromise(tx.objectStore(META_STORE).get(ROSTER_KEY));
      if (typeof raw !== "string") return null;
      const parsed = JSON.parse(raw) as unknown;
      if (!Array.isArray(parsed)) return null;
      const entries: AuthenticatedRosterEntry[] = [];
      for (const item of parsed) {
        if (
          item &&
          typeof item === "object" &&
          typeof item.id === "string" &&
          typeof item.name === "string"
        ) {
          entries.push({ id: item.id, name: item.name });
        }
      }
      return entries;
    } catch {
      return null;
    }
  }

  async function clearAuthenticatedRoster(): Promise<void> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return;
    try {
      const tx = db.transaction(META_STORE, "readwrite");
      tx.objectStore(META_STORE).delete(ROSTER_KEY);
      await txPromise(tx);
    } catch {
      // best-effort
    }
  }

  // ─── per-conversation opened content ──────────────────────────────────

  // One newest-wins write queue per cache key: overlapping saves of the same
  // key coalesce (the newest snapshot wins), while different keys run
  // independently. The map stays small — one entry per (route, convo) pair
  // ever saved in this page's life.
  const saveQueues = new Map<string, (request: SaveRequest) => Promise<void>>();

  /** The single readwrite transaction: per-entry put + retention. No
   * clear/re-put, so concurrent writes to different keys all survive. The
   * just-written row is immune to its own retention pass. */
  async function writeContent(key: string, request: SaveRequest): Promise<void> {
    if (!db) return;
    try {
      const tx = db.transaction(CONTENT_STORE, "readwrite");
      const store = tx.objectStore(CONTENT_STORE);
      store.put({
        key,
        state: request.state,
        origin: request.origin,
        ts: request.now,
        bytes: request.bytes,
      });
      const rows = ((await reqPromise(store.getAll())) as ContentRow[])
        .filter((row) => row && typeof row.key === "string")
        .sort((a, b) => a.ts - b.ts);
      let count = rows.length;
      let total = rows.reduce((sum, row) => sum + rowBytes(row), 0);
      for (const row of rows) {
        if (count <= effectiveLimits.maxEntries && total <= effectiveLimits.maxTotalBytes) break;
        if (row.key === key) continue; // the new row never evicts itself
        store.delete(row.key);
        count -= 1;
        total -= rowBytes(row);
      }
      await txPromise(tx);
    } catch (err) {
      diag("warn", "cache.write_failed", { key, ...errorFields(err) });
    }
  }

  async function saveOpenedContent(
    profileRoute: string,
    convoId: string,
    origin: string | null,
    state: unknown,
    options?: { now?: number },
  ): Promise<void> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return;

    const key = makeContentCacheKey(profileRoute, convoId);
    const serialized = JSON.stringify(state);
    const byteCount = serialized.length; // approximation

    if (byteCount > effectiveLimits.maxEntryBytes) {
      // Oversize skip: bytes + cap in the log, no side effects.
      diag("info", "cache.write_skipped", {
        convo: convoId,
        route: profileRoute,
        bytes: byteCount,
        cap: effectiveLimits.maxEntryBytes,
      });
      return;
    }

    let queue = saveQueues.get(key);
    if (!queue) {
      queue = createNewestWins((request) => writeContent(key, request));
      saveQueues.set(key, queue);
    }
    await queue({ state, origin, bytes: byteCount, now: options?.now ?? Date.now() });
  }

  async function getOpenedContent(
    profileRoute: string | null,
    convoId: string,
  ): Promise<CachedContent | null> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return null;

    const key = makeContentCacheKey(profileRoute, convoId);
    try {
      const tx = db.transaction(CONTENT_STORE, "readonly");
      const req = tx.objectStore(CONTENT_STORE).get(key);
      const result = await reqPromise(req);
      if (result === undefined) return null;
      return { state: result.state, origin: result.origin };
    } catch (err) {
      diag("warn", "cache.read_failed", { key, ...errorFields(err) });
      return null;
    }
  }

  async function clearOriginContent(origin: string): Promise<void> {
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return;

    try {
      const tx = db.transaction(CONTENT_STORE, "readwrite");
      const store = tx.objectStore(CONTENT_STORE);
      const index = store.index("origin");

      // Read all entries for this origin
      const req = index.getAll(origin);
      const entries = await reqPromise(req);
      for (const entry of entries) {
        store.delete(entry.key);
      }
      await txPromise(tx);
    } catch {
      // best-effort
    }
  }

  async function purgeOrigin(origin: string): Promise<void> {
    await clearOrigin(origin);
    await clearOriginContent(origin);
  }

  /** Clear every cloud-origin cache (self logout / self revoke). Direct
   * remote origins are untouched — they are purged explicitly, not by roster.
   * Also clears the authenticated roster so a fresh auth can't diff against
   * stale prior devices (the roster *is* cloud metadata, not direct cache). */
  async function purgeCloud(): Promise<void> {
    await clearAuthenticatedRoster();
    if (!dbAvailable && !dbFailed) await openDb();
    if (!db || !dbAvailable) return;
    const isCloud = (o: unknown): o is string =>
      typeof o === "string" && o.startsWith("cloud://");

    try {
      const originsTx = db.transaction(ORIGIN_LIST_STORE, "readwrite");
      const originStore = originsTx.objectStore(ORIGIN_LIST_STORE);
      const keys = await reqPromise(originStore.getAllKeys());
      for (const key of keys) {
        if (isCloud(key)) originStore.delete(key);
      }
    } catch {
      // best-effort
    }

    try {
      const contentTx = db.transaction(CONTENT_STORE, "readwrite");
      const contentStore = contentTx.objectStore(CONTENT_STORE);
      const entries = await reqPromise(contentStore.getAll());
      for (const entry of entries as ContentRow[]) {
        if (isCloud(entry.origin)) contentStore.delete(entry.key);
      }
    } catch {
      // best-effort
    }
  }

  async function close(): Promise<void> {
    if (db) {
      db.close();
      db = null;
      dbAvailable = false;
    }
  }

  // Open on creation
  await openDb();

  return {
    saveOriginList,
    getOriginList,
    listOrigins,
    clearOrigin,
    saveAuthenticatedRoster,
    getAuthenticatedRoster,
    saveOpenedContent,
    getOpenedContent,
    clearOriginContent,
    purgeOrigin,
    purgeCloud,
    close,
  };
}

// One shared cache per page: desktop, browser and mobile all use this single
// IndexedDB database (no shell gate). Lazily created; best-effort.
let sharedCache: Promise<ConversationCache> | null = null;

export function getSharedConversationCache(): Promise<ConversationCache> {
  if (!sharedCache) sharedCache = createConversationCache();
  return sharedCache;
}