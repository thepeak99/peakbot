//! Existing-DB upgrade contract: a GENUINE schema-v1 database (with
//! pre-existing account, session and chain state) must open after the v2
//! change, migrate to v2 exactly once, preserve prior state, and gain an
//! empty usable `push_tokens` table — and a restart at v2 must not re-run
//! migrations.
//!
//! RED on purpose: the binary still ships `SCHEMA_VERSION = 1` with the
//! wholesale `MIGRATION_1` (`Store::open` re-runs v1 on every open while
//! `version < SCHEMA_VERSION`), so the v1 fixture never reaches v2 today.
//!
//! The fixture below mirrors today's `MIGRATION_1` verbatim: v1 is frozen
//! history, so this copy must NOT drift when later migrations evolve. A
//! fresh post-change DB cannot substitute — only a real v1 file exercises
//! the upgrade path.

use peakbot_relay::store::Store;
use rusqlite::params;

/// The frozen v1 schema — byte-for-byte the current `MIGRATION_1` in
/// `src/store.rs`.
const V1_SCHEMA: &str = r#"
CREATE TABLE schema_version (version INTEGER NOT NULL);
INSERT INTO schema_version VALUES (0);

CREATE TABLE accounts (
  id       INTEGER PRIMARY KEY,
  issuer   TEXT NOT NULL,
  subject  TEXT NOT NULL,
  UNIQUE (issuer, subject));

CREATE TABLE sessions (
  token_hash BLOB PRIMARY KEY CHECK (length(token_hash) = 32),
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL) WITHOUT ROWID;
CREATE INDEX sessions_by_account ON sessions(account_id);

CREATE TABLE chain_entries (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  seq        INTEGER NOT NULL CHECK (seq >= 0),
  bytes      BLOB NOT NULL,
  PRIMARY KEY (account_id, seq)) WITHOUT ROWID;

CREATE TABLE pending_devices (
  device_id  BLOB PRIMARY KEY CHECK (length(device_id) = 32),
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  card       BLOB NOT NULL,
  expires_at INTEGER NOT NULL);
CREATE INDEX pending_by_account ON pending_devices(account_id);

CREATE TABLE letters (
  id         BLOB PRIMARY KEY CHECK (length(id) = 16),
  pending_id BLOB NOT NULL REFERENCES pending_devices(device_id) ON DELETE CASCADE,
  active_id  BLOB NOT NULL CHECK (length(active_id) = 32),
  to_pending INTEGER NOT NULL CHECK (to_pending IN (0,1)),
  sealed     BLOB NOT NULL CHECK (length(sealed) <= 8192));
CREATE INDEX letters_by_active ON letters(active_id);

UPDATE schema_version SET version = 1;
"#;

/// Deterministic clock values: `NOW` sits far below the session's
/// `EXPIRES_AT`, so the pre-existing session is live without a wall clock.
const NOW: u64 = 1_000_000_000;
const EXPIRES_AT: i64 = 4_000_000_000;
const TOKEN_HASH: [u8; 32] = [7u8; 32];

/// Read `schema_version` with a raw connection (the store's own conn is
/// private and holds the exclusive lock while alive).
fn schema_version(path: &std::path::Path) -> i64 {
    let conn = rusqlite::Connection::open(path).expect("open db");
    conn.query_row("SELECT version FROM schema_version", [], |r| r.get(0))
        .expect("schema_version row")
}

#[test]
fn v1_db_upgrades_to_v2_exactly_once_and_restarts_clean() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("relay.db");

    // ---- Build a genuine schema-v1 database with pre-existing state.
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(V1_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO accounts (id, issuer, subject) VALUES (1, 'fake-issuer', 'v1-user')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions (token_hash, account_id, expires_at) VALUES (?1, 1, ?2)",
        params![TOKEN_HASH, EXPIRES_AT],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO chain_entries (account_id, seq, bytes) VALUES (1, 0, ?1)",
        [b"v1-genesis-entry".to_vec()],
    )
    .unwrap();
    drop(conn);

    // ---- The upgrade: the v1 file opens and migrates to v2 exactly once.
    let store = Store::open(&db).unwrap_or_else(|e| {
        panic!(
            "existing v1 DB must open after the v2 change (a naive wholesale \
             MIGRATION_1 re-run fails here), got {e:?}"
        )
    });
    // Prior state stays usable through the store's own query paths.
    assert!(
        store.session_live(TOKEN_HASH, NOW),
        "pre-existing session survives the v1→v2 migration"
    );
    drop(store); // release the exclusive lock so the raw inspections below can run

    let conn = rusqlite::Connection::open(&db).expect("open db");
    assert_eq!(
        schema_version(&db),
        2,
        "schema_version must read 2 after the one-time v1→v2 migration"
    );
    assert_eq!(
        conn.query_row("SELECT subject FROM accounts WHERE id = 1", [], |r| r
            .get::<_, String>(0))
            .expect("account row preserved"),
        "v1-user",
        "the pre-existing account row is preserved"
    );
    assert_eq!(
        conn.query_row(
            "SELECT expires_at FROM sessions WHERE token_hash = ?1",
            params![TOKEN_HASH],
            |r| r.get::<_, i64>(0)
        )
        .expect("session row preserved"),
        EXPIRES_AT,
        "the pre-existing session row is preserved verbatim"
    );
    assert_eq!(
        conn.query_row(
            "SELECT bytes FROM chain_entries WHERE account_id = 1 AND seq = 0",
            [],
            |r| r.get::<_, Vec<u8>>(0)
        )
        .expect("chain row preserved"),
        b"v1-genesis-entry".to_vec(),
        "the pre-existing chain state is preserved"
    );
    // The v2 migration adds an EMPTY, usable push_tokens table (shape per the
    // push_registry.rs PushRow contract: PK (account_id, token) + session_hash).
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM push_tokens", [], |r| r.get(0))
        .expect("push_tokens table exists after the migration");
    assert_eq!(count, 0, "push_tokens starts empty on an upgraded DB");
    conn.execute(
        "INSERT INTO push_tokens (account_id, token, session_hash) VALUES (1, 'post-upgrade-tok', ?1)",
        params![TOKEN_HASH],
    )
    .expect("push_tokens is usable (insert works on an upgraded DB)");
    drop(conn);

    // ---- Restart at v2: no migration re-runs, everything is intact.
    let store2 = Store::open(&db)
        .unwrap_or_else(|e| panic!("restart on a v2 DB must not re-run migrations, got {e:?}"));
    drop(store2);
    assert_eq!(schema_version(&db), 2, "restart leaves schema_version at 2");
    let conn = rusqlite::Connection::open(&db).expect("open db");
    let tokens: Vec<String> = conn
        .prepare("SELECT token FROM push_tokens")
        .expect("push_tokens survives the restart")
        .query_map([], |r| r.get(0))
        .expect("query push_tokens")
        .collect::<Result<_, _>>()
        .expect("read push_tokens");
    assert_eq!(
        tokens,
        vec!["post-upgrade-tok".to_string()],
        "the pre-restart registration survives; nothing was re-created or dropped"
    );
}
