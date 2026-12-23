//! The schema, its indexes and full-text objects, and every migration from an
//! older store.

use super::*;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS messages (
    id              INTEGER PRIMARY KEY,
    -- The account's name, as its config entry spells it. NOCASE so a name
    -- compares the way the rules and the query language compare it, and so
    -- every index on the column is built for that comparison.
    account         TEXT NOT NULL COLLATE NOCASE,
    imap_uid        INTEGER,
    imap_folder     TEXT,
    uidvalidity     INTEGER,
    rfc_message_id  TEXT,
    date            INTEGER NOT NULL,
    from_name       TEXT,
    from_addr       TEXT NOT NULL,
    to_addrs        TEXT NOT NULL DEFAULT '',
    cc_addrs        TEXT NOT NULL DEFAULT '',
    subject         TEXT NOT NULL DEFAULT '',
    in_reply_to     TEXT,
    flags           INTEGER NOT NULL DEFAULT 0,
    size_bytes      INTEGER NOT NULL DEFAULT 0,
    thread_id       INTEGER,
    -- The message this one replies to, when that message is in the store.
    parent_id       INTEGER
);
CREATE TABLE IF NOT EXISTS bodies (
    message_id  INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    raw         BLOB NOT NULL
);
-- The plain text extracted from `bodies.raw`. It lives apart from
-- `messages` for the same reason the raw bytes do: it is the one enormous
-- field (megabytes per message at the tail, ~19 KB on average) and inline
-- it made every `messages` row its own scattered page read, so any scan of
-- the hot table paid for text it did not look at. Only the searcher, the
-- body-reading rules and the reader fetch it, and each does so by id.
CREATE TABLE IF NOT EXISTS message_text (
    message_id  INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    body_text   TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_sync
    ON messages(account, imap_folder, uidvalidity, imap_uid);
-- The three 'newest first' access paths the message list uses: whole
-- store, one account, one server folder (folder switching and
-- folder-scoped queries; descendant folders are scanned per path and
-- merged, so each arm is a pure index range walk).
--
-- Each carries the columns the list renders and the columns the optional
-- slot filters read, so a list scan is index-only. That matters because
-- `messages` rows are fat — `body_text` is stored inline, ~20 KB per row —
-- so every row lookup is its own scattered page read, while the payload
-- these indexes carry is a few MB for the whole corpus.
-- Defined in `LIST_INDEXES` (not here) because `thread_id` is added by
-- migration, so they can only be built after that column exists.

CREATE TABLE IF NOT EXISTS headers (
    message_id  INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    raw_name    TEXT NOT NULL,
    value       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_headers_msg  ON headers(message_id);
-- Header values are never a search key, only a payload: every read is
-- 'the values of these header names' or 'the headers of this message'.
-- Carrying `message_id` between the two makes the by-name read covering,
-- which it was not — it used to index-scan and then fetch every matching
-- row for the id alone.
CREATE INDEX IF NOT EXISTS idx_headers_by_name ON headers(name, message_id, value);

-- Attachment *metadata*: what parts a message carries, for listing them
-- and for answering `has:attachment`. The bytes are not here — they are
-- already in `bodies.raw`, base64 inside the message they came from, and
-- storing them again cost more than the rest of the store put together.
-- Anything needing the bytes decodes that part on demand, which is what
-- `cid:` inline images have always done.
CREATE TABLE IF NOT EXISTS attachments (
    id          INTEGER PRIMARY KEY,
    message_id  INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    mime_type   TEXT NOT NULL,
    file_name   TEXT,
    content_id  TEXT,
    size_bytes  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_attachments_msg ON attachments(message_id);

CREATE TABLE IF NOT EXISTS folders (
    id    INTEGER PRIMARY KEY,
    path  TEXT NOT NULL UNIQUE,
    -- 1 = a `file` action names this path outright, so the folder stays in
    -- the list with no messages in it; 0 = it exists only for its placements
    -- and goes when the last one does.
    declared INTEGER NOT NULL DEFAULT 0,
    -- 0 = a `file ... limit <n>` ranked this folder past the nth, so the
    -- folder list leaves it out. What is filed there stays filed.
    listed INTEGER NOT NULL DEFAULT 1
);
-- Where a `file ... sort <key>` rule puts a folder among its siblings: 1 is
-- first. Keyed by path and not by folder id, because a templated path is
-- ranked at every level it has and the levels above the leaf are branches of
-- the tree the sidebar draws, not folders holding mail. A path missing here
-- is unranked and keeps its place in name order.
CREATE TABLE IF NOT EXISTS folder_ranks (
    path  TEXT PRIMARY KEY,
    rank  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS imap_folders (
    account     TEXT NOT NULL COLLATE NOCASE,
    path        TEXT NOT NULL,
    -- 0 = discovered on the server but excluded from sync (ignored_folders);
    -- still a valid move/archive/trash target.
    synced      INTEGER NOT NULL DEFAULT 1,
    -- 1 = synchronized like any other folder (hidden_folders), but left out
    -- of the folder list; its messages still appear in account-wide views.
    hidden      INTEGER NOT NULL DEFAULT 0,
    -- The RFC 6154 SPECIAL-USE role the server declared for this mailbox
    -- ('trash', 'drafts', 'all', ...), or NULL where it declared none. It
    -- is what names the trash on a server that spells its folders in a
    -- language, or a place, this program does not recognize.
    special_use TEXT,
    PRIMARY KEY(account, path)
);
CREATE TABLE IF NOT EXISTS imap_sync_state (
    account         TEXT NOT NULL COLLATE NOCASE,
    path            TEXT NOT NULL,
    uidvalidity     INTEGER NOT NULL,
    highest_modseq  INTEGER NOT NULL,
    PRIMARY KEY(account, path)
);
CREATE TABLE IF NOT EXISTS placements (
    message_id  INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    folder_id   INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    UNIQUE(message_id, folder_id)
);
CREATE INDEX IF NOT EXISTS idx_placements_folder ON placements(folder_id);
-- A message's tags. `manual` says who owns the row: 0 the rules, 1 the
-- user, 2 the user taking the tag off. A 2 row carries no tag. It holds the
-- name against the message, so the unique key turns the rules' insert into
-- a no-op and every read of the table passes it over.
CREATE TABLE IF NOT EXISTS tags (
    message_id  INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    tag         TEXT NOT NULL,
    manual      INTEGER NOT NULL DEFAULT 0,
    UNIQUE(message_id, tag)
);
CREATE INDEX IF NOT EXISTS idx_tags_tag ON tags(tag);

-- The reader's note on a message, written with `m n`. Local only, like
-- manual tags: it never reaches the server.
CREATE TABLE IF NOT EXISTS notes (
    message_id  INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    note        TEXT NOT NULL
);

-- Messages whose classification-visible state changed (new or refreshed
-- rows, flags, folder, thread id) since the rules last ran over them. Every
-- such writer enqueues inside its own transaction, so the queue survives a
-- crash and no change can be classified away silently. The rules worker
-- drains it and reclassifies only these messages; a ruleset change ignores
-- it and sweeps the store instead.
CREATE TABLE IF NOT EXISTS reclassify_queue (
    message_id  INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE
);

-- The keys `thread` rules chose, which join messages into one thread the
-- way a shared Message-ID does. `thread_key_scan` records which messages
-- the rules have looked at, since most choose no key at all. Both hold
-- what one version of the rules said (`meta.thread_keys_for`) and are
-- emptied when that changes. A message's text never changes after ingest,
-- so its keys stay valid for as long as the rules do. `scanned_at` is the
-- moment the rules first looked, the `now` their `age` and `date:today`
-- are judged against for good, so a key does not lapse as mail ages.
CREATE TABLE IF NOT EXISTS thread_keys (
    message_id  INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    key         TEXT NOT NULL,
    PRIMARY KEY (message_id, key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS thread_key_scan (
    message_id  INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    scanned_at  INTEGER
);

-- The message event log: what the reader did to a message that the server
-- has not yet been seen to carry. `messages` holds the resolved state; this
-- is the authority behind it while a row exists — a server report that
-- disagrees is resolved against it (`store/events.rs`), not adopted.
--
-- One row per open event: the message (NULL once a delete has removed the
-- row), its server identity when the event was made (a move captures the
-- folder it left), the kind (`read`, `flagged`, `flag_color`, `move`,
-- `delete`), a flag's value or a move's target.
--
-- `rev` counts local changes, `pushed_rev` records which of them reached the
-- server. They differ exactly while a push is owed, which is what makes the
-- log safe against a mark made mid-push: confirming revision N cannot
-- retire the intent of revision N+1, even when the two hold equal values.
-- `disputes` counts how many times the server has contradicted an event it
-- had already been sent — the second one is another client speaking, not a
-- stale snapshot, and hands the message over to it.
--
-- `touched_at` (milliseconds since the epoch) is when the reader last made
-- the event. For `EVENT_GRACE` after it, no server report is allowed to say
-- anything about that field of the message: the reader is still acting on
-- it, every snapshot in that window was fetched before they finished, and
-- the app answers for the message alone.
CREATE TABLE IF NOT EXISTS message_events (
    id           INTEGER PRIMARY KEY,
    message_id   INTEGER REFERENCES messages(id) ON DELETE CASCADE,
    account      TEXT NOT NULL COLLATE NOCASE,
    folder       TEXT NOT NULL,
    uidvalidity  INTEGER NOT NULL,
    uid          INTEGER NOT NULL,
    kind         TEXT NOT NULL,
    value        INTEGER,
    target       TEXT,
    touched_at   INTEGER NOT NULL DEFAULT 0,
    rev          INTEGER NOT NULL DEFAULT 1,
    pushed_rev   INTEGER NOT NULL DEFAULT 0,
    disputes     INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_message_events_message_kind
    ON message_events(message_id, kind);
CREATE INDEX IF NOT EXISTS idx_message_events_identity
    ON message_events(account, folder, uidvalidity, uid);
CREATE INDEX IF NOT EXISTS idx_message_events_owed
    ON message_events(account) WHERE pushed_rev != rev;

-- The account event log: what the reader did to an account, apart from its
-- messages, that the server has not yet been seen to carry — a folder
-- created, renamed or deleted (`folder_create`, `folder_rename`,
-- `folder_delete`; `path` the folder, `target` a rename's destination) and a
-- sent letter owed to a folder (`append`; `payload` the message). The store
-- is written first and the server told from the push thread; a folder
-- listing is resolved against the open events (`store/account_events.rs`)
-- with the same `rev`/`pushed_rev`/`disputes` rules as `message_events`.
CREATE TABLE IF NOT EXISTS account_events (
    id           INTEGER PRIMARY KEY,
    account      TEXT NOT NULL COLLATE NOCASE,
    kind         TEXT NOT NULL,
    path         TEXT NOT NULL,
    target       TEXT,
    payload      BLOB,
    touched_at   INTEGER NOT NULL DEFAULT 0,
    rev          INTEGER NOT NULL DEFAULT 1,
    pushed_rev   INTEGER NOT NULL DEFAULT 0,
    disputes     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_account_events_owed
    ON account_events(account) WHERE pushed_rev != rev;

-- JMAP emails are keyed by server-assigned string ids. Each id gets a
-- stable numeric alias so JMAP messages can reuse the IMAP-shaped message
-- identity (uidvalidity JMAP_UIDVALIDITY, imap_uid = alias).
CREATE TABLE IF NOT EXISTS jmap_ids (
    account     TEXT NOT NULL COLLATE NOCASE,
    email_id    TEXT NOT NULL,
    uid         INTEGER NOT NULL,
    PRIMARY KEY(account, email_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_jmap_ids_uid ON jmap_ids(account, uid);
-- POP3 messages are keyed by the server's UIDL string, the only identity a
-- message keeps between sessions. Each one gets a stable numeric alias, so a
-- mailbox left on the server is recognized, and downloaded once instead of
-- on every pass.
CREATE TABLE IF NOT EXISTS pop3_ids (
    account  TEXT NOT NULL COLLATE NOCASE,
    uidl     TEXT NOT NULL,
    uid      INTEGER NOT NULL,
    PRIMARY KEY(account, uidl)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_pop3_ids_uid ON pop3_ids(account, uid);
-- JMAP Email state is one token per account, not per folder.
CREATE TABLE IF NOT EXISTS jmap_sync_state (
    account      TEXT PRIMARY KEY COLLATE NOCASE,
    email_state  TEXT NOT NULL,
    sync_after   TEXT
);

-- `seen_*` are harvested from the messages and rebuilt by every reap;
-- `picked_*` are the user's own choices in the composer and, like
-- `color`, are theirs to keep — no reap writes them.
CREATE TABLE IF NOT EXISTS address_book (
    id           INTEGER PRIMARY KEY,
    addr         TEXT NOT NULL UNIQUE,
    name         TEXT,
    color        TEXT,
    first_seen   INTEGER NOT NULL DEFAULT 0,
    last_seen    INTEGER NOT NULL DEFAULT 0,
    seen_count   INTEGER NOT NULL DEFAULT 0,
    picked_count INTEGER NOT NULL DEFAULT 0,
    last_picked  INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS meta (
    key    TEXT PRIMARY KEY,
    value  TEXT NOT NULL
);

-- Letters waiting for the outgoing server. Each one is also a draft row in
-- `messages`, in the Outbox folder, so it lists and reads like mail; this
-- row holds what submitting it needs. `raw` is kept apart from `bodies`
-- because it is exactly the bytes that go out. `next_attempt` is Unix
-- seconds; `held` = 1 means retrying stopped and the letter waits for the
-- writer.
CREATE TABLE IF NOT EXISTS outbox (
    message_id    INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    sender        TEXT NOT NULL,
    recipients    TEXT NOT NULL,
    raw           BLOB NOT NULL,
    attempts      INTEGER NOT NULL DEFAULT 0,
    next_attempt  INTEGER NOT NULL DEFAULT 0,
    last_error    TEXT,
    held          INTEGER NOT NULL DEFAULT 0
);

-- Drafts the MCP server wrote, which an agent is shown without a
-- passphrase. The mark follows a draft through every save.
CREATE TABLE IF NOT EXISTS mcp_drafts (
    message_id  INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE
);

-- The slow query log (`o d S`): each statement that ran for 200 ms or
-- longer, in canonical form (literals and parameters as `?`). `*_ms` are
-- milliseconds; `first_seen` and `last_seen` are Unix milliseconds.
CREATE TABLE IF NOT EXISTS slow_queries (
    sql         TEXT PRIMARY KEY,
    count       INTEGER NOT NULL,
    total_ms    INTEGER NOT NULL,
    max_ms      INTEGER NOT NULL,
    first_seen  INTEGER NOT NULL,
    last_seen   INTEGER NOT NULL
) WITHOUT ROWID;
";

/// The three 'newest first' list access paths, created after the
/// `thread_id`/`parent_id` migrations because they carry those columns.
/// Each one covers everything a listed row renders (threading included)
/// plus the columns the optional slot filters read, so a list scan never
/// touches a `messages` row.
///
/// `id DESC` follows `date DESC` in every key so the walk order is total
/// before any payload column is reached. Without it, messages sharing a
/// date come out in `flags` order — and marking one read rewrites `flags`,
/// which reshuffled the list under the reader.
const LIST_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS idx_messages_list_date
    ON messages(date DESC, id DESC, account, imap_folder, flags, size_bytes,
                from_name, from_addr, subject, thread_id, parent_id);
CREATE INDEX IF NOT EXISTS idx_messages_list_account
    ON messages(account, date DESC, id DESC, imap_folder, flags, size_bytes,
                from_name, from_addr, subject, thread_id, parent_id);
CREATE INDEX IF NOT EXISTS idx_messages_list_folder
    ON messages(account, imap_folder, date DESC, id DESC, flags, size_bytes,
                from_name, from_addr, subject, thread_id, parent_id);
";

/// Names of the [`LIST_INDEXES`], for the migration that rebuilds a shape
/// predating one of its payload columns.
const LIST_INDEX_NAMES: [&str; 3] = [
    "idx_messages_list_date",
    "idx_messages_list_account",
    "idx_messages_list_folder",
];

/// Full-text index over sender/subject/body, kept in sync by triggers.
/// Created separately because it must come after the body_text migration.
///
/// The tokenizer keeps `-` and `_` inside tokens so an FTS token is exactly
/// the query language's word "segment" (a run of `[\\p{L}\\p{N}_-]`): a
/// quoted term in a MATCH expression then means the same thing as the
/// corpus evaluator's bounded-word match, which lets queries push their
/// text terms down into the index without changing results. Diacritics are
/// kept (`remove_diacritics 0`) to match the case-only folding of the
/// in-memory matcher.
/// The indexed columns now live in two tables, so the external-content
/// source is a view joining them. FTS5 reads it for `rebuild` and
/// `integrity-check`; ordinary matching never touches it.
const FTS_CONTENT_VIEW: &str = "
CREATE VIEW IF NOT EXISTS messages_fts_content AS
    SELECT m.id AS id, m.from_name AS from_name, m.from_addr AS from_addr,
           m.subject AS subject,
           (SELECT t.body_text FROM message_text t WHERE t.message_id = m.id)
               AS body_text
    FROM messages m;
";

/// External-content FTS5 has to be handed the *old* column values to retire
/// an entry, so every trigger reads the body from `message_text` alongside
/// the row it fires for. The delete arms fire BEFORE, not AFTER: the text is
/// still reachable then, whereas after the row is gone `ON DELETE CASCADE`
/// may already have taken it, which would retire the entry against the wrong
/// text and corrupt the index.
///
/// `message_text` carries its own triggers because a message is inserted
/// before its text is: the row indexed by `messages_fts_ai` has no body yet,
/// and `message_text_fts_ai` is what replaces that entry with the real one.
const FTS_SCHEMA: &str = "
CREATE VIRTUAL TABLE messages_fts USING fts5(
    from_name, from_addr, subject, body_text,
    content='messages_fts_content', content_rowid='id',
    tokenize=\"unicode61 remove_diacritics 0 tokenchars '_-'\"
);
";

/// The trigger set that keeps the index in step with the tables. Split
/// from the table above because a released store may carry an older set:
/// they are replaceable on their own, without reindexing anything.
const FTS_TRIGGERS: &str = "
CREATE TRIGGER messages_fts_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, from_name, from_addr, subject, body_text)
    VALUES (new.id, new.from_name, new.from_addr, new.subject,
            (SELECT body_text FROM message_text WHERE message_id = new.id));
END;
CREATE TRIGGER messages_fts_bd BEFORE DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, from_name, from_addr, subject, body_text)
    VALUES ('delete', old.id, old.from_name, old.from_addr, old.subject,
            (SELECT body_text FROM message_text WHERE message_id = old.id));
END;
CREATE TRIGGER messages_fts_au AFTER UPDATE ON messages
WHEN old.from_name IS NOT new.from_name
  OR old.from_addr IS NOT new.from_addr
  OR old.subject IS NOT new.subject
BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, from_name, from_addr, subject, body_text)
    VALUES ('delete', old.id, old.from_name, old.from_addr, old.subject,
            (SELECT body_text FROM message_text WHERE message_id = old.id));
    INSERT INTO messages_fts(rowid, from_name, from_addr, subject, body_text)
    VALUES (new.id, new.from_name, new.from_addr, new.subject,
            (SELECT body_text FROM message_text WHERE message_id = new.id));
END;
CREATE TRIGGER message_text_fts_ai AFTER INSERT ON message_text BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, from_name, from_addr, subject, body_text)
    SELECT 'delete', m.id, m.from_name, m.from_addr, m.subject, NULL
    FROM messages m WHERE m.id = new.message_id;
    INSERT INTO messages_fts(rowid, from_name, from_addr, subject, body_text)
    SELECT m.id, m.from_name, m.from_addr, m.subject, new.body_text
    FROM messages m WHERE m.id = new.message_id;
END;
CREATE TRIGGER message_text_fts_au AFTER UPDATE ON message_text BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, from_name, from_addr, subject, body_text)
    SELECT 'delete', m.id, m.from_name, m.from_addr, m.subject, old.body_text
    FROM messages m WHERE m.id = old.message_id;
    INSERT INTO messages_fts(rowid, from_name, from_addr, subject, body_text)
    SELECT m.id, m.from_name, m.from_addr, m.subject, new.body_text
    FROM messages m WHERE m.id = new.message_id;
END;
-- Deleting a message fires this too, by cascade — but only after the parent
-- row is gone, so both arms select nothing and the entry stays retired
-- exactly once, by `messages_fts_bd`.
CREATE TRIGGER message_text_fts_bd BEFORE DELETE ON message_text BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, from_name, from_addr, subject, body_text)
    SELECT 'delete', m.id, m.from_name, m.from_addr, m.subject, old.body_text
    FROM messages m WHERE m.id = old.message_id;
    INSERT INTO messages_fts(rowid, from_name, from_addr, subject, body_text)
    SELECT m.id, m.from_name, m.from_addr, m.subject, NULL
    FROM messages m WHERE m.id = old.message_id;
END;
";

/// Retires the full-text index and everything that writes to it. Every
/// trigger name any released schema has used belongs here: one left behind
/// outlives the table it writes to, and the next write fails on it. That is
/// reachable by downgrade — an older build re-adds `messages.body_text` on
/// open, which makes this migration run again against newer triggers.
/// The trigger names alone, for replacing the set in place. Every name any
/// released schema has used belongs here, for the same reason
/// [`DROP_FTS_OBJECTS`] carries them: one left behind writes to the index
/// twice.
const DROP_FTS_TRIGGERS: &str = "
DROP TRIGGER IF EXISTS messages_fts_ai;
DROP TRIGGER IF EXISTS messages_fts_ad;
DROP TRIGGER IF EXISTS messages_fts_bd;
DROP TRIGGER IF EXISTS messages_fts_au;
DROP TRIGGER IF EXISTS message_text_fts_ai;
DROP TRIGGER IF EXISTS message_text_fts_au;
DROP TRIGGER IF EXISTS message_text_fts_bd;
";

const DROP_FTS_OBJECTS: &str = "
DROP TRIGGER IF EXISTS messages_fts_ai;
DROP TRIGGER IF EXISTS messages_fts_ad;
DROP TRIGGER IF EXISTS messages_fts_bd;
DROP TRIGGER IF EXISTS messages_fts_au;
DROP TRIGGER IF EXISTS message_text_fts_ai;
DROP TRIGGER IF EXISTS message_text_fts_au;
DROP TRIGGER IF EXISTS message_text_fts_bd;
DROP TABLE IF EXISTS messages_fts;
";

/// Brings the store behind `conn` up to the current schema: creates what is
/// missing and carries a store written by any older version forward.
/// `account_ids` is the numbering a store keyed by account number is
/// renamed from.
pub(super) fn migrate(
    conn: &Connection,
    account_ids: &[(i64, String)],
) -> Result<(), Box<dyn Error>> {
    // Stores written before an account was its name key their rows by a
    // number. The tables holding that key are set aside here, rebuilt by
    // the schema below, and refilled from the old ones with the numbers
    // rewritten to the names the config file gave them — the only record
    // of which account a number stood for, and what makes this a rename
    // rather than a refetch.
    let set_aside = if has_column(conn, "messages", "account_id")? {
        eprintln!("inboxctl: keying the store by account name (one time)");
        set_aside_numbered_tables(conn)?
    } else {
        Vec::new()
    };
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch(FTS_CONTENT_VIEW)?;
    if !set_aside.is_empty() {
        refill_by_account_name(conn, &set_aside, account_ids)?;
    }
    if !has_column(conn, "jmap_sync_state", "sync_after")? {
        conn.execute("ALTER TABLE jmap_sync_state ADD COLUMN sync_after TEXT", [])?;
    }
    // Migration for stores whose `thread` keys predate `age` in key rules.
    let _ = conn.execute("ALTER TABLE thread_key_scan ADD COLUMN scanned_at INTEGER", []);
    // Migration for stores created before manual tags existed.
    let _ = conn.execute("ALTER TABLE tags ADD COLUMN manual INTEGER NOT NULL DEFAULT 0", []);
    // Migration for stores created before thread ids existed. The indexes
    // live here (not in SCHEMA) so they run after the columns exist.
    let _ = conn.execute("ALTER TABLE messages ADD COLUMN thread_id INTEGER", []);
    // Migration for stores created before reply links were recorded.
    let _ = conn.execute("ALTER TABLE messages ADD COLUMN parent_id INTEGER", []);
    // Migration for stores created before ignored folders were recorded.
    let _ = conn.execute(
        "ALTER TABLE imap_folders ADD COLUMN synced INTEGER NOT NULL DEFAULT 1",
        [],
    );
    // Migration for stores created before hidden folders were recorded.
    let _ = conn.execute(
        "ALTER TABLE imap_folders ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0",
        [],
    );
    // Migration for stores created before folder roles were recorded.
    let _ = conn.execute("ALTER TABLE imap_folders ADD COLUMN special_use TEXT", []);
    // Migration for stores that queued flags, moves and deletes in three
    // tables of their own. Their open rows fold into the event log with
    // their standing kept, and the tables go.
    fold_queues_into_events(conn)?;
    // Migration for stores created before rules could declare a folder.
    // Existing rows default to 0; the next classification declares the
    // ones the rules file names.
    let _ = conn.execute(
        "ALTER TABLE folders ADD COLUMN declared INTEGER NOT NULL DEFAULT 0",
        [],
    );
    // Migration for stores created before `file` could sort or limit
    // the folders it names. Existing rows are listed, which is what a
    // ruleset asking for neither leaves behind. The rank moved out to
    // `folder_ranks` when it grew to cover the levels above a folder,
    // so a store carrying the column loses it.
    let _ =
        conn.execute("ALTER TABLE folders ADD COLUMN listed INTEGER NOT NULL DEFAULT 1", []);
    let _ = conn.execute("ALTER TABLE folders DROP COLUMN rank", []);
    // Migration for address books kept before the composer counted
    // what was chosen from it. Existing rows start at never-picked
    // and are ranked by the harvested columns alone until they are.
    let _ = conn.execute(
        "ALTER TABLE address_book ADD COLUMN picked_count INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE address_book ADD COLUMN last_picked INTEGER NOT NULL DEFAULT 0",
        [],
    );
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_messages_thread ON messages(thread_id)",
        [],
    )?;
    // A list index built before `thread_id` joined the payload no longer
    // covers a list read, which would turn every listed row back into a
    // scattered lookup on a fat `messages` row. One built before `id`
    // joined the key orders same-date messages by `flags`, so marking one
    // read moves it. Drop the stale shape so the create below rebuilds
    // it; that scan happens once per upgrade.
    for index in LIST_INDEX_NAMES {
        let stale = conn.query_row(
            "SELECT sql NOT LIKE '%thread_id%' OR sql NOT LIKE '%parent_id%'
                    OR sql NOT LIKE '%date DESC, id DESC%'
             FROM sqlite_master WHERE type = 'index' AND name = ?1",
            params![index],
            |row| row.get::<_, bool>(0),
        );
        if matches!(stale, Ok(true)) {
            conn.execute(&format!("DROP INDEX {index}"), [])?;
        }
    }
    conn.execute_batch(LIST_INDEXES)?;
    // Superseded indexes. The narrow date ones are prefixes of the list
    // indexes above and the old header one lacked `message_id`, so every
    // plan they served is unchanged or better — dropping them only stops
    // paying to maintain a second copy of the same key. Building the
    // replacements scans the table once; that happens on the first open
    // after upgrading and never again.
    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_messages_date;
         DROP INDEX IF EXISTS idx_messages_account_date;
         DROP INDEX IF EXISTS idx_messages_folder_date;
         DROP INDEX IF EXISTS idx_headers_name;",
    )?;
    let mut compact = false;
    // Migration for stores that kept raw bodies inline in messages:
    // move them to `bodies`.
    if has_column(conn, "messages", "body")? {
        crate::debug_log!("{}", crate::labels::diagnostics::inboxctl_moving_raw_message_bodies_out());
        conn.execute_batch(
            "BEGIN;
             INSERT OR REPLACE INTO bodies (message_id, raw)
                 SELECT id, body FROM messages WHERE body IS NOT NULL;
             ALTER TABLE messages DROP COLUMN body;
             COMMIT;",
        )?;
        compact = true;
    }
    // Migration for stores that kept the extracted text inline: move it
    // to `message_text`. The FTS objects read `messages.body_text`, so
    // they go before the column does; `ensure_fts` builds them back
    // against the content view and reindexes.
    if has_column(conn, "messages", "body_text")? {
        crate::debug_log!("{}", crate::labels::diagnostics::inboxctl_moving_message_text_out_message());
        conn.execute_batch(&format!(
            "BEGIN;
             {DROP_FTS_OBJECTS}
             INSERT OR REPLACE INTO message_text (message_id, body_text)
                 SELECT id, body_text FROM messages WHERE body_text IS NOT NULL;
             ALTER TABLE messages DROP COLUMN body_text;
             COMMIT;"
        ))?;
        compact = true;
    }
    // Migration for stores that kept a second copy of the attachment
    // payloads. Nothing ever read the column back, and the bytes remain
    // in `bodies.raw`, so this drops a duplicate rather than data.
    if has_column(conn, "attachments", "content")? {
        crate::debug_log!("{}", crate::labels::diagnostics::inboxctl_dropping_duplicated_attachment_payloads_one());
        conn.execute("ALTER TABLE attachments DROP COLUMN content", [])?;
        compact = true;
    }
    // Migration for stores filled before an attachment could take its
    // name from its `Content-Type`. The nameless rows are re-derived
    // from the raw messages they belong to, which is where every one of
    // them came from; a message whose raw copy is gone keeps them.
    if conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM meta WHERE key = 'attachment_names_from_type')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        crate::debug_log!("{}", crate::labels::diagnostics::inboxctl_naming_attachments_from_their_content());
        name_attachments_from_content_type(conn)?;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('attachment_names_from_type', '1')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )?;
    }
    // Migration for stores filled before a named inline file counted as
    // an attachment.
    if conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM meta WHERE key = 'inline_attachments')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        crate::debug_log!("{}", crate::labels::diagnostics::inboxctl_recording_inline_attachments());
        record_inline_attachments(conn)?;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('inline_attachments', '1')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )?;
    }
    EmailStore::ensure_fts(conn)?;
    if compact {
        // Dropping a column rewrites the rows but leaves the pages where
        // they were, and the whole point of the move is dense pages.
        crate::debug_log!("{}", crate::labels::diagnostics::inboxctl_compacting_store_one_time_this());
        conn.execute("VACUUM", [])?;
    }
    Ok(())
}

impl EmailStore {
    /// Creates the FTS index if missing, and rebuilds it when its tokenizer
    /// predates segment-exact `tokenchars` (one-time full reindex).
    fn ensure_fts(conn: &Connection) -> Result<(), Box<dyn Error>> {
        let existing: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'messages_fts'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        // An index predating segment-exact `tokenchars`, or one still reading
        // its content straight from `messages`, has to be rebuilt: neither
        // setting can be altered in place.
        let stale = |sql: &str| {
            !sql.contains("tokenchars '_-'")
                || !sql.contains("content='messages_fts_content'")
        };
        match existing {
            Some(sql) if !stale(&sql) => return Self::refresh_fts_triggers(conn),
            Some(_) => conn.execute_batch(DROP_FTS_OBJECTS)?,
            None => {}
        }
        crate::debug_log!("{}", crate::labels::diagnostics::inboxctl_building_search_index_one_time());
        conn.execute_batch(FTS_SCHEMA)?;
        conn.execute_batch(FTS_TRIGGERS)?;
        conn.execute("INSERT INTO messages_fts(messages_fts) VALUES('rebuild')", [])?;
        Ok(())
    }

    /// Brings an existing index's triggers up to the current set. The index
    /// contents are unaffected — every replacement so far has only narrowed
    /// when a trigger fires, never what it writes — so this costs a few DDL
    /// statements rather than a reindex of the corpus.
    ///
    /// What it is for: `messages_fts_au` used to fire on any update to a
    /// `messages` row, and its arms re-tokenize the whole body. Rethreading
    /// writes `thread_id`, marking writes `flags`, archiving writes the
    /// folder — none of them touch indexed text, and all of them paid a full
    /// reindex of the message per row. The guarded trigger skips them.
    fn refresh_fts_triggers(conn: &Connection) -> Result<(), Box<dyn Error>> {
        let current: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'trigger' AND name = 'messages_fts_au'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        // The guard is what marks the current set; an older one lacks it.
        if current.is_some_and(|sql| sql.contains("old.from_name IS NOT new.from_name")) {
            return Ok(());
        }
        crate::debug_log!("{}", crate::labels::diagnostics::inboxctl_replacing_search_index_triggers());
        conn.execute_batch(DROP_FTS_TRIGGERS)?;
        conn.execute_batch(FTS_TRIGGERS)?;
        Ok(())
    }
}

/// The tables an account number could appear in, oldest first so a store
/// that predates some of them simply has fewer to move.
const ACCOUNT_KEYED_TABLES: [&str; 5] =
    ["messages", "imap_folders", "imap_sync_state", "jmap_ids", "jmap_sync_state"];

/// Moves every table still keyed by `account_id` out of the way under a
/// `_numbered` name, so the schema recreates it in the current shape.
/// Returns the ones moved. `legacy_alter_table` keeps the rename from
/// rewriting the FTS triggers to follow `messages`; they are dropped and
/// reinstalled around the refill instead.
fn set_aside_numbered_tables(conn: &Connection) -> Result<Vec<&'static str>, Box<dyn Error>> {
    let mut moved = Vec::new();
    conn.pragma_update(None, "legacy_alter_table", true)?;
    for table in ACCOUNT_KEYED_TABLES {
        if !has_column(conn, table, "account_id")? {
            continue;
        }
        conn.execute(&format!("DROP TABLE IF EXISTS {table}_numbered"), [])?;
        conn.execute(&format!("ALTER TABLE {table} RENAME TO {table}_numbered"), [])?;
        moved.push(table);
    }
    conn.pragma_update(None, "legacy_alter_table", false)?;
    Ok(moved)
}

/// Copies the set-aside rows back into the rebuilt tables, turning each
/// `account_id` into the name `ids` pairs it with. A number no configured
/// account claims keeps its digits: it belongs to an account that is gone,
/// and the next sync clears it out with every other folder nobody lists.
///
/// Only the columns both shapes share are carried, so a store old enough to
/// be missing a column gets that column's default rather than an error.
fn refill_by_account_name(
    conn: &Connection,
    tables: &[&str],
    ids: &[(i64, String)],
) -> Result<(), Box<dyn Error>> {
    // A copy into `messages` would otherwise fire the insert trigger and
    // index every message a second time. The index itself is keyed by
    // message id, which the copy preserves, so it stays valid; the triggers
    // are put back by the index step further down this open.
    conn.execute_batch(DROP_FTS_TRIGGERS)?;
    for table in tables {
        let source = format!("{table}_numbered");
        let old = columns_of(conn, &source)?;
        let carried = columns_of(conn, table)?
            .into_iter()
            .filter(|column| {
                old.contains(column) || (column == "account" && old.iter().any(|c| c == "account_id"))
            })
            .collect::<Vec<_>>();
        let selected = carried
            .iter()
            .map(|column| if column == "account" { "account_id" } else { column.as_str() })
            .collect::<Vec<_>>();
        conn.execute(
            &format!(
                "INSERT INTO {table} ({}) SELECT {} FROM {source}",
                carried.join(", "),
                selected.join(", ")
            ),
            [],
        )?;
        for (id, name) in ids {
            conn.execute(
                &format!("UPDATE {table} SET account = ?1 WHERE account = ?2"),
                params![name, id.to_string()],
            )?;
        }
        conn.execute(&format!("DROP TABLE {source}"), [])?;
    }
    Ok(())
}

fn columns_of(conn: &Connection, table: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1)")?;
    let columns = stmt
        .query_map(params![table], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns)
}

/// Whether `table` exists and carries `column`.
/// Folds the queues an older store kept — `pending_flags`, `pending_moves`,
/// `pending_deletes` — into `message_events`, then drops them. A flag row
/// from before revisions were recorded starts owing a push, which re-sends
/// a change that may already have landed: harmless, and the alternative
/// would claim the server agrees without having asked. A flag row whose
/// message has no server identity (the local copy of a move) takes the
/// identity the move recorded.
fn fold_queues_into_events(conn: &Connection) -> Result<(), Box<dyn Error>> {
    let has_table = |name: &str| -> Result<bool, Box<dyn Error>> {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![name],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    };
    if has_table("pending_flags")? {
        for column in ["rev INTEGER NOT NULL DEFAULT 1", "pushed_rev INTEGER NOT NULL DEFAULT 0",
            "disputes INTEGER NOT NULL DEFAULT 0", "flag_color INTEGER",
            "touched_at INTEGER NOT NULL DEFAULT 0"]
        {
            let _ = conn.execute(&format!("ALTER TABLE pending_flags ADD COLUMN {column}"), []);
        }
        let has_moves = has_table("pending_moves")?;
        let identity = if has_moves {
            "COALESCE(mv.old_folder, m.imap_folder), COALESCE(mv.uidvalidity, m.uidvalidity), COALESCE(mv.uid, m.imap_uid)"
        } else {
            "m.imap_folder, m.uidvalidity, m.imap_uid"
        };
        let join = if has_moves { "LEFT JOIN pending_moves mv ON mv.message_id = m.id" } else { "" };
        for (kind, column) in [("read", "read"), ("flagged", "flagged"), ("flag_color", "flag_color")] {
            conn.execute(
                &format!(
                    "INSERT OR IGNORE INTO message_events
                         (message_id, account, folder, uidvalidity, uid, kind, value,
                          touched_at, rev, pushed_rev, disputes)
                     SELECT p.message_id, m.account, {identity}, '{kind}', p.{column},
                            p.touched_at, p.rev, p.pushed_rev, p.disputes
                     FROM pending_flags p JOIN messages m ON m.id = p.message_id {join}
                     WHERE p.{column} IS NOT NULL
                       AND COALESCE({identity_uid}) IS NOT NULL",
                    identity_uid = if has_moves { "mv.uid, m.imap_uid" } else { "m.imap_uid" },
                ),
                [],
            )?;
        }
        conn.execute("DROP TABLE pending_flags", [])?;
    }
    if has_table("pending_moves")? {
        conn.execute(
            "INSERT OR IGNORE INTO message_events
                 (message_id, account, folder, uidvalidity, uid, kind, target, touched_at)
             SELECT p.message_id, m.account, p.old_folder, p.uidvalidity, p.uid, 'move',
                    p.target_folder, 0
             FROM pending_moves p JOIN messages m ON m.id = p.message_id",
            [],
        )?;
        conn.execute("DROP TABLE pending_moves", [])?;
    }
    if has_table("pending_deletes")? {
        conn.execute(
            "INSERT INTO message_events (account, folder, uidvalidity, uid, kind, touched_at)
             SELECT account, folder, uidvalidity, uid, 'delete', 0 FROM pending_deletes",
            [],
        )?;
        conn.execute("DROP TABLE pending_deletes", [])?;
    }
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, Box<dyn Error>> {
    let mut stmt = conn.prepare("SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2")?;
    Ok(stmt.query_row(params![table, column], |row| row.get::<_, i64>(0))? > 0)
}
