//! SQLite persistence for chats and messages, with FTS5 full-text search.
//!
//! UI-independent: nothing here knows about Slint. Design points:
//! - one connection behind a mutex, WAL journal, `synchronous=NORMAL`
//! - schema versioned through `PRAGMA user_version` (see [`migrate`])
//! - message history is paginated (`recent_messages`); callers never need to
//!   load a whole conversation into memory
//! - inserts are idempotent, so repeated history syncs cannot duplicate rows

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use rusqlite::{params, Connection};

pub type Result<T> = rusqlite::Result<T>;

#[derive(Clone, Debug, Default)]
pub struct StoredMsg {
    pub ts: i64,
    pub mine: bool,
    pub sender: String,
    pub text: String,
    /// WhatsApp message id; the identity used to drop duplicates. None for legacy/imported rows.
    pub wa_id: Option<String>,
    /// Full address of the author (needed to quote, react to or star a message in a group).
    pub sender_jid: Option<String>,
    pub starred: bool,
    /// Id and text preview of the message this one replies to.
    pub reply_id: Option<String>,
    pub reply_text: Option<String>,
    pub edited: bool,
    /// Revoked ("deleted for everyone"); the text has been erased.
    pub deleted: bool,
    pub forwarded: bool,
}

#[derive(Clone, Debug)]
pub struct StoredChat {
    pub jid: String,
    pub name: String,
    pub unread: i32,
    pub last_ts: i64,
    pub last_text: String,
    pub last_mine: bool,
    pub pinned: bool,
    pub archived: bool,
    /// 0 = not muted, -1 = muted indefinitely, otherwise the end time in ms since the epoch.
    pub mute_until: i64,
    pub favorite: bool,
    pub marked_unread: bool,
    /// In the account's "locked chats" folder: kept out of the main list, search and unread counts.
    pub locked: bool,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub jid: String,
    pub name: String,
    pub snippet: String,
}

static DB: OnceLock<Mutex<Connection>> = OnceLock::new();

const SCHEMA_VERSION: i32 = 8;

/// Open (creating if needed) the database and apply migrations.
pub fn open(path: &Path) -> Result<()> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    // Keep the page cache small: ~2 MB.
    conn.pragma_update(None, "cache_size", -2000)?;
    migrate(&conn)?;
    let _ = DB.set(Mutex::new(conn));
    Ok(())
}

fn migrate(conn: &Connection) -> Result<()> {
    let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE chats (
                 jid     TEXT PRIMARY KEY,
                 name    TEXT NOT NULL DEFAULT '',
                 unread  INTEGER NOT NULL DEFAULT 0,
                 last_ts INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE messages (
                 id       INTEGER PRIMARY KEY,
                 chat_jid TEXT NOT NULL,
                 ts       INTEGER NOT NULL,
                 mine     INTEGER NOT NULL,
                 sender   TEXT NOT NULL DEFAULT '',
                 text     TEXT NOT NULL
             );
             CREATE INDEX messages_chat_ts ON messages(chat_jid, ts);
             CREATE INDEX chats_last_ts ON chats(last_ts);
             CREATE VIRTUAL TABLE messages_fts USING fts5(
                 text, content='messages', content_rowid='id',
                 tokenize='unicode61 remove_diacritics 2'
             );
             CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
                 INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
             END;
             CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
                 INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
             END;
             CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
                 INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
                 INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
             END;
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
    }
    if version < 2 {
        // Phone-number user -> LID user, so both addresses of one person share a chat.
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE aliases (pn TEXT PRIMARY KEY, lid TEXT NOT NULL);
             PRAGMA user_version = 2;
             COMMIT;",
        )?;
    }
    if version < 3 {
        // Message identity (dedupe by WhatsApp id) and a durable outbox for sends that failed.
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE messages ADD COLUMN wa_id TEXT;
             CREATE UNIQUE INDEX messages_wa_id ON messages(chat_jid, wa_id) WHERE wa_id IS NOT NULL;
             CREATE TABLE outbox (
                 id       INTEGER PRIMARY KEY,
                 chat_jid TEXT NOT NULL,
                 ts       INTEGER NOT NULL,
                 text     TEXT NOT NULL
             );
             PRAGMA user_version = 3;
             COMMIT;",
        )?;
    }
    if version < 4 {
        // Replies, stars, edits, deletions, reactions and per-chat flags (pin/archive/mute/favorite/unread).
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE messages ADD COLUMN sender_jid TEXT;
             ALTER TABLE messages ADD COLUMN starred   INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE messages ADD COLUMN reply_id  TEXT;
             ALTER TABLE messages ADD COLUMN reply_text TEXT;
             ALTER TABLE messages ADD COLUMN edited    INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE messages ADD COLUMN deleted   INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE messages ADD COLUMN forwarded INTEGER NOT NULL DEFAULT 0;
             CREATE TABLE reactions (
                 chat_jid TEXT NOT NULL,
                 wa_id    TEXT NOT NULL,
                 reactor  TEXT NOT NULL,
                 emoji    TEXT NOT NULL,
                 PRIMARY KEY (chat_jid, wa_id, reactor)
             );
             ALTER TABLE outbox ADD COLUMN reply_id TEXT;
             ALTER TABLE outbox ADD COLUMN reply_sender TEXT;
             ALTER TABLE outbox ADD COLUMN reply_text TEXT;
             ALTER TABLE chats ADD COLUMN pinned   INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE chats ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE chats ADD COLUMN mute_until INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE chats ADD COLUMN favorite INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE chats ADD COLUMN marked_unread INTEGER NOT NULL DEFAULT 0;
             PRAGMA user_version = 4;
             COMMIT;",
        )?;
    }
    if version < 5 {
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE outbox ADD COLUMN forwarded INTEGER NOT NULL DEFAULT 0;
             PRAGMA user_version = 5;
             COMMIT;",
        )?;
    }
    if version < 6 {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE media (
                 chat_jid TEXT NOT NULL,
                 wa_id    TEXT NOT NULL,
                 kind     TEXT NOT NULL,
                 meta     BLOB NOT NULL,
                 thumb    TEXT,
                 path     TEXT,
                 PRIMARY KEY (chat_jid, wa_id)
             );
             PRAGMA user_version = 6;
             COMMIT;",
        )?;
    }
    if version < 7 {
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE chats ADD COLUMN locked INTEGER NOT NULL DEFAULT 0;
             CREATE TABLE contacts (jid TEXT PRIMARY KEY, name TEXT NOT NULL);
             PRAGMA user_version = 7;
             COMMIT;",
        )?;
    }
    if version < 8 {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE receipts (chat_jid TEXT NOT NULL, wa_id TEXT NOT NULL, level INTEGER NOT NULL, PRIMARY KEY (chat_jid, wa_id));
             PRAGMA user_version = 8;
             COMMIT;",
        )?;
    }
    debug_assert!(SCHEMA_VERSION == 8);
    Ok(())
}

/// Remember (phone-number user, LID user) pairs. Returns how many were new or changed.
pub fn add_aliases(pairs: &[(String, String)]) -> Result<usize> {
    with(|c| {
        c.execute_batch("BEGIN")?;
        let mut changed = 0;
        for (pn, lid) in pairs {
            changed += c
                .prepare_cached(
                    "INSERT INTO aliases(pn, lid) VALUES (?1, ?2)
                     ON CONFLICT(pn) DO UPDATE SET lid = excluded.lid WHERE aliases.lid != excluded.lid",
                )?
                .execute(params![pn, lid])?;
        }
        c.execute_batch("COMMIT")?;
        Ok(changed)
    })
}

/// Seed the alias table from the protocol library's own phone<->LID table in its
/// session database (read-only). That table is an internal detail of the pinned
/// `whatsapp-rust-sqlite-storage` version, so a missing table or unexpected shape
/// is treated as "nothing to import", never as an error. Returns how many aliases were new.
pub fn import_session_aliases(session_db: &Path) -> Result<usize> {
    use rusqlite::OpenFlags;
    if !session_db.exists() {
        return Ok(0);
    }
    let conn = Connection::open_with_flags(session_db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let has_table: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'lid_pn_mapping'",
        [],
        |r| r.get(0),
    )?;
    if has_table == 0 {
        return Ok(0);
    }
    let digits = |s: String| s.chars().filter(|c| c.is_ascii_digit()).collect::<String>();
    let pairs: Vec<(String, String)> = match conn.prepare("SELECT phone_number, lid FROM lid_pn_mapping") {
        Ok(mut st) => st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .filter_map(|r| r.ok())
            .map(|(pn, lid)| (digits(pn), digits(lid)))
            .filter(|(pn, lid)| !pn.is_empty() && !lid.is_empty())
            .collect(),
        Err(_) => return Ok(0), // columns changed: do not guess
    };
    drop(conn);
    add_aliases(&pairs)
}

pub fn load_aliases() -> Result<std::collections::HashMap<String, String>> {
    with(|c| {
        let mut st = c.prepare("SELECT pn, lid FROM aliases")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect()
    })
}

fn looks_numeric(name: &str) -> bool {
    name.is_empty() || name.trim_start_matches('+').chars().all(|c| c.is_ascii_digit())
}

/// Fold every phone-number chat that has a known LID alias into the LID chat:
/// messages move over, unread counts add up, the better (non-numeric) name wins.
/// Returns the number of chats merged away.
pub fn merge_alias_chats() -> Result<usize> {
    with(|c| {
        let pairs: Vec<(String, String)> = {
            let mut st = c.prepare(
                "SELECT a.pn || '@s.whatsapp.net', a.lid || '@lid' FROM aliases a
                 JOIN chats p ON p.jid = a.pn || '@s.whatsapp.net'",
            )?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            rows.collect::<Result<_>>()?
        };
        if pairs.is_empty() {
            return Ok(0);
        }
        c.execute_batch("BEGIN")?;
        let r = (|| -> Result<()> {
            for (pn_jid, lid_jid) in &pairs {
                let (pn_name, pn_unread, pn_ts): (String, i32, i64) = c.query_row(
                    "SELECT name, unread, last_ts FROM chats WHERE jid = ?1",
                    params![pn_jid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                let lid_row: Option<(String, i32, i64)> = c
                    .query_row("SELECT name, unread, last_ts FROM chats WHERE jid = ?1", params![lid_jid], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .ok();
                match lid_row {
                    None => {
                        c.execute(
                            "INSERT INTO chats(jid, name, unread, last_ts) VALUES (?1, ?2, ?3, ?4)",
                            params![lid_jid, pn_name, pn_unread, pn_ts],
                        )?;
                    }
                    Some((lid_name, lid_unread, lid_ts)) => {
                        let name = if looks_numeric(&lid_name) && !looks_numeric(&pn_name) { pn_name } else { lid_name };
                        c.execute(
                            "UPDATE chats SET name = ?2, unread = ?3, last_ts = ?4 WHERE jid = ?1",
                            params![lid_jid, name, lid_unread + pn_unread, lid_ts.max(pn_ts)],
                        )?;
                    }
                }
                // A message present under both addresses (same id) stays once: the copy is dropped.
                c.execute("UPDATE OR IGNORE messages SET chat_jid = ?2 WHERE chat_jid = ?1", params![pn_jid, lid_jid])?;
                c.execute("DELETE FROM messages WHERE chat_jid = ?1", params![pn_jid])?;
                c.execute("UPDATE outbox SET chat_jid = ?2 WHERE chat_jid = ?1", params![pn_jid, lid_jid])?;
                c.execute("UPDATE OR IGNORE media SET chat_jid = ?2 WHERE chat_jid = ?1", params![pn_jid, lid_jid])?;
                c.execute("DELETE FROM media WHERE chat_jid = ?1", params![pn_jid])?;
                // Flags set on either address survive (mute: forever (-1) beats a timestamp).
                c.execute(
                    "UPDATE chats SET
                        pinned = MAX(pinned, (SELECT pinned FROM chats WHERE jid = ?2)),
                        archived = MAX(archived, (SELECT archived FROM chats WHERE jid = ?2)),
                        favorite = MAX(favorite, (SELECT favorite FROM chats WHERE jid = ?2)),
                        marked_unread = MAX(marked_unread, (SELECT marked_unread FROM chats WHERE jid = ?2)),
                        locked = MAX(locked, (SELECT locked FROM chats WHERE jid = ?2)),
                        mute_until = CASE WHEN mute_until = -1 OR (SELECT mute_until FROM chats WHERE jid = ?2) = -1 THEN -1
                                          ELSE MAX(mute_until, (SELECT mute_until FROM chats WHERE jid = ?2)) END
                     WHERE jid = ?1",
                    params![lid_jid, pn_jid],
                )?;
                c.execute("DELETE FROM chats WHERE jid = ?1", params![pn_jid])?;
            }
            Ok(())
        })();
        match r {
            Ok(()) => c.execute_batch("COMMIT")?,
            Err(e) => {
                let _ = c.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        Ok(pairs.len())
    })
}

fn with<T>(f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let db = DB.get().ok_or(rusqlite::Error::InvalidQuery)?;
    let guard = db.lock().unwrap_or_else(|p| p.into_inner());
    f(&guard)
}

fn upsert_chat_on(conn: &Connection, jid: &str, name: &str) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO chats(jid, name) VALUES (?1, COALESCE((SELECT name FROM contacts WHERE jid = ?1 AND name != ''), ?2))
         ON CONFLICT(jid) DO UPDATE SET name = CASE
             WHEN EXISTS (SELECT 1 FROM contacts WHERE jid = chats.jid AND name != '') THEN chats.name
             WHEN excluded.name != '' THEN excluded.name
             ELSE chats.name END",
    )?
    .execute(params![jid, name])?;
    Ok(())
}

/// Insert unless the message is already stored. Returns true if inserted.
///
/// With a WhatsApp id the id alone decides (two people saying "ok" in the same second are two
/// messages). A row stored earlier without an id is adopted instead of duplicated when it is the
/// same text from the same side within 2 s. Without an id, the older exact-match rule applies.
fn insert_message_on(conn: &Connection, jid: &str, m: &StoredMsg) -> Result<bool> {
    let n = match &m.wa_id {
        Some(id) => {
            let exists: bool = conn
                .prepare_cached("SELECT 1 FROM messages WHERE chat_jid = ?1 AND wa_id = ?2")?
                .exists(params![jid, id])?;
            if exists {
                return Ok(false);
            }
            let adopted = conn
                .prepare_cached(
                    "UPDATE messages SET wa_id = ?2, sender_jid = COALESCE(sender_jid, ?6), reply_id = COALESCE(reply_id, ?7), reply_text = COALESCE(reply_text, ?8) WHERE id = (
                         SELECT id FROM messages
                         WHERE chat_jid = ?1 AND wa_id IS NULL AND mine = ?3 AND text = ?4 AND ts BETWEEN ?5 - 2 AND ?5 + 2
                         ORDER BY abs(ts - ?5) LIMIT 1)",
                )?
                .execute(params![jid, id, m.mine as i64, m.text, m.ts, m.sender_jid, m.reply_id, m.reply_text])?;
            if adopted > 0 {
                return Ok(false);
            }
            conn.prepare_cached(
                "INSERT INTO messages(chat_jid, ts, mine, sender, text, wa_id, sender_jid, reply_id, reply_text, forwarded)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?
            .execute(params![jid, m.ts, m.mine as i64, m.sender, m.text, id, m.sender_jid, m.reply_id, m.reply_text, m.forwarded as i64])?
        }
        None => conn
            .prepare_cached(
                "INSERT INTO messages(chat_jid, ts, mine, sender, text)
                 SELECT ?1, ?2, ?3, ?4, ?5
                 WHERE NOT EXISTS (SELECT 1 FROM messages WHERE chat_jid = ?1 AND ts = ?2 AND mine = ?3 AND text = ?5)",
            )?
            .execute(params![jid, m.ts, m.mine as i64, m.sender, m.text])?,
    };
    if n > 0 {
        conn.prepare_cached("UPDATE chats SET last_ts = max(last_ts, ?2) WHERE jid = ?1")?
            .execute(params![jid, m.ts])?;
    }
    Ok(n > 0)
}

/// A send the server rejected, kept so it survives a restart (shown as "Not sent").
#[derive(Clone, Debug, PartialEq)]
pub struct Failed {
    pub jid: String,
    pub ts: i64,
    pub text: String,
    /// Message being replied to: (id, author address or None for our own message, quoted text).
    pub reply: Option<(String, Option<String>, String)>,
    pub forwarded: bool,
}

pub fn add_failed(f: &Failed) -> Result<()> {
    with(|c| {
        let (rid, rsender, rtext) = match &f.reply {
            Some((i, s, t)) => (Some(i.clone()), s.clone(), Some(t.clone())),
            None => (None, None, None),
        };
        c.prepare_cached(
            "INSERT INTO outbox(chat_jid, ts, text, reply_id, reply_sender, reply_text, forwarded)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 WHERE NOT EXISTS (SELECT 1 FROM outbox WHERE chat_jid = ?1 AND ts = ?2 AND text = ?3)",
        )?
        .execute(params![f.jid, f.ts, f.text, rid, rsender, rtext, f.forwarded as i64])?;
        Ok(())
    })
}

pub fn remove_failed(jid: &str, ts: i64, text: &str) -> Result<()> {
    with(|c| {
        c.prepare_cached("DELETE FROM outbox WHERE chat_jid = ?1 AND ts = ?2 AND text = ?3")?.execute(params![jid, ts, text])?;
        Ok(())
    })
}

pub fn load_failed() -> Result<Vec<Failed>> {
    with(|c| {
        let mut st = c.prepare("SELECT chat_jid, ts, text, reply_id, reply_sender, reply_text, forwarded FROM outbox ORDER BY ts, id")?;
        let rows = st.query_map([], |r| {
            let rid: Option<String> = r.get(3)?;
            Ok(Failed {
                jid: r.get(0)?,
                ts: r.get(1)?,
                text: r.get(2)?,
                reply: rid.map(|i| (i, r.get(4).ok().flatten(), r.get::<_, Option<String>>(5).ok().flatten().unwrap_or_default())),
                forwarded: r.get::<_, i64>(6)? != 0,
            })
        })?;
        rows.collect()
    })
}

/// Record one message (creating/renaming the chat as needed).
pub fn add_message(jid: &str, name: &str, m: &StoredMsg) -> Result<bool> {
    with(|c| {
        upsert_chat_on(c, jid, name)?;
        insert_message_on(c, jid, m)
    })
}

/// Record many conversations in one transaction (history sync).
pub fn add_batch(convs: &[(String, String, Vec<StoredMsg>)]) -> Result<usize> {
    with(|c| {
        c.execute_batch("BEGIN")?;
        let mut added = 0;
        let r = (|| -> Result<()> {
            for (jid, name, msgs) in convs {
                upsert_chat_on(c, jid, name)?;
                for m in msgs {
                    if insert_message_on(c, jid, m)? {
                        added += 1;
                    }
                }
            }
            Ok(())
        })();
        match r {
            Ok(()) => c.execute_batch("COMMIT")?,
            Err(e) => {
                let _ = c.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        Ok(added)
    })
}

pub fn set_unread(jid: &str, n: i32) -> Result<()> {
    with(|c| {
        c.prepare_cached("UPDATE chats SET unread = ?2 WHERE jid = ?1")?.execute(params![jid, n])?;
        Ok(())
    })
}

pub fn rename_chat(jid: &str, name: &str) -> Result<()> {
    with(|c| upsert_chat_on(c, jid, name))
}

/// All chats, oldest activity first, each with its last message text for the list preview.
pub fn load_chats() -> Result<Vec<StoredChat>> {
    with(|c| {
        let mut st = c.prepare(
            "SELECT c.jid, c.name, c.unread, c.last_ts,
                    COALESCE((SELECT CASE WHEN m.deleted = 1 THEN 'This message was deleted' ELSE m.text END FROM messages m WHERE m.chat_jid = c.jid ORDER BY m.ts DESC LIMIT 1), ''),
                    COALESCE((SELECT mine FROM messages m WHERE m.chat_jid = c.jid ORDER BY m.ts DESC LIMIT 1), 0),
                    c.pinned, c.archived, c.mute_until, c.favorite, c.marked_unread, c.locked
             FROM chats c ORDER BY c.last_ts ASC",
        )?;
        let rows = st.query_map([], |r| {
            Ok(StoredChat { jid: r.get(0)?, name: r.get(1)?, unread: r.get(2)?, last_ts: r.get(3)?, last_text: r.get(4)?, last_mine: r.get::<_, i64>(5)? != 0,
                pinned: r.get::<_, i64>(6)? != 0,
                archived: r.get::<_, i64>(7)? != 0,
                mute_until: r.get(8)?,
                favorite: r.get::<_, i64>(9)? != 0,
                marked_unread: r.get::<_, i64>(10)? != 0,
                locked: r.get::<_, i64>(11)? != 0,
            })
        })?;
        rows.collect()
    })
}

const MSG_COLS: &str = "ts, mine, sender, text, wa_id, sender_jid, starred, reply_id, reply_text, edited, deleted, forwarded";

fn row_to_msg(r: &rusqlite::Row) -> Result<StoredMsg> {
    Ok(StoredMsg {
        ts: r.get(0)?,
        mine: r.get::<_, i64>(1)? != 0,
        sender: r.get(2)?,
        text: r.get(3)?,
        wa_id: r.get(4)?,
        sender_jid: r.get(5)?,
        starred: r.get::<_, i64>(6)? != 0,
        reply_id: r.get(7)?,
        reply_text: r.get(8)?,
        edited: r.get::<_, i64>(9)? != 0,
        deleted: r.get::<_, i64>(10)? != 0,
        forwarded: r.get::<_, i64>(11)? != 0,
    })
}

/// One message by its WhatsApp id.
pub fn get_message(jid: &str, wa_id: &str) -> Result<Option<StoredMsg>> {
    with(|c| {
        let sql = format!("SELECT {MSG_COLS} FROM messages WHERE chat_jid = ?1 AND wa_id = ?2");
        match c.query_row(&sql, params![jid, wa_id], row_to_msg) {
            Ok(m) => Ok(Some(m)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    })
}

/// What is known about the attachment of one message.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaRow {
    pub wa_id: String,
    /// "photo", "video", "audio", "voice", "document" or "sticker".
    pub kind: String,
    /// Path of the small preview image on disk, if the message carried one.
    pub thumb: Option<String>,
    /// Path of the downloaded original, once the user has downloaded it.
    pub path: Option<String>,
}

/// Remember how to download a message's attachment. `meta` is the encoded protocol sub-message
/// (without its inline thumbnail). Idempotent: the first record of a message wins.
pub fn put_media(jid: &str, wa_id: &str, kind: &str, meta: &[u8], thumb: Option<&str>) -> Result<()> {
    with(|c| {
        c.prepare_cached("INSERT OR IGNORE INTO media(chat_jid, wa_id, kind, meta, thumb) VALUES (?1, ?2, ?3, ?4, ?5)")?
            .execute(params![jid, wa_id, kind, meta, thumb])?;
        Ok(())
    })
}

pub fn set_media_path(jid: &str, wa_id: &str, path: &str) -> Result<()> {
    with(|c| {
        c.execute("UPDATE media SET path = ?3 WHERE chat_jid = ?1 AND wa_id = ?2", params![jid, wa_id, path])?;
        Ok(())
    })
}

/// Attachments of one chat (without the download metadata).
pub fn media_for_chat(jid: &str) -> Result<Vec<MediaRow>> {
    with(|c| {
        let mut st = c.prepare_cached("SELECT wa_id, kind, thumb, path FROM media WHERE chat_jid = ?1")?;
        let rows = st.query_map(params![jid], |r| {
            Ok(MediaRow { wa_id: r.get(0)?, kind: r.get(1)?, thumb: r.get(2)?, path: r.get(3)? })
        })?;
        rows.collect()
    })
}

/// An attachment together with the message it belongs to, for the media browser.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaListing {
    pub media: MediaRow,
    pub ts: i64,
    pub text: String,
}

/// Newest attachments of a chat (deleted messages excluded).
pub fn media_listing(jid: &str, limit: usize) -> Result<Vec<MediaListing>> {
    with(|c| {
        let mut st = c.prepare_cached(
            "SELECT d.wa_id, d.kind, d.thumb, d.path, m.ts, m.text
             FROM media d JOIN messages m ON m.chat_jid = d.chat_jid AND m.wa_id = d.wa_id
             WHERE d.chat_jid = ?1 AND m.deleted = 0 ORDER BY m.ts DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![jid, limit as i64], |r| {
            Ok(MediaListing {
                media: MediaRow { wa_id: r.get(0)?, kind: r.get(1)?, thumb: r.get(2)?, path: r.get(3)? },
                ts: r.get(4)?,
                text: r.get(5)?,
            })
        })?;
        rows.collect()
    })
}

/// Newest (timestamp, text) of messages that contain a web link.
pub fn link_messages(jid: &str, limit: usize) -> Result<Vec<(i64, String)>> {
    with(|c| {
        let mut st = c.prepare_cached(
            "SELECT ts, text FROM messages WHERE chat_jid = ?1 AND deleted = 0
             AND (text LIKE '%http://%' OR text LIKE '%https://%') ORDER BY ts DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![jid, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    })
}

/// (kind, encoded sub-message) needed to download one attachment.
pub fn media_meta(jid: &str, wa_id: &str) -> Result<Option<(String, Vec<u8>)>> {
    with(|c| {
        match c.query_row("SELECT kind, meta FROM media WHERE chat_jid = ?1 AND wa_id = ?2", params![jid, wa_id], |r| Ok((r.get(0)?, r.get(1)?))) {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    })
}

/// Returns true if a row changed (the message exists in this chat).
fn update_msg(jid: &str, wa_id: &str, set: &str, extra: Option<&str>) -> Result<bool> {
    with(|c| {
        let sql = format!("UPDATE messages SET {set} WHERE chat_jid = ?1 AND wa_id = ?2");
        let n = match extra {
            Some(x) => c.execute(&sql.replace("?X", "?3"), params![jid, wa_id, x])?,
            None => c.execute(&sql, params![jid, wa_id])?,
        };
        Ok(n > 0)
    })
}

pub fn set_starred(jid: &str, wa_id: &str, on: bool) -> Result<bool> {
    update_msg(jid, wa_id, if on { "starred = 1" } else { "starred = 0" }, None)
}

/// Replace the text of an edited message and flag it.
pub fn set_edited(jid: &str, wa_id: &str, new_text: &str) -> Result<bool> {
    update_msg(jid, wa_id, "text = ?X, edited = 1", Some(new_text))
}

/// Revoked for everyone: keep the row (so it shows "This message was deleted") but erase the text.
pub fn set_deleted(jid: &str, wa_id: &str) -> Result<bool> {
    with(|c| {
        c.execute("DELETE FROM reactions WHERE chat_jid = ?1 AND wa_id = ?2", params![jid, wa_id])?;
        Ok(())
    })?;
    update_msg(jid, wa_id, "text = '', deleted = 1, starred = 0", None)
}

/// "Delete for me": the row disappears locally.
pub fn delete_message(jid: &str, wa_id: &str) -> Result<bool> {
    with(|c| {
        c.execute("DELETE FROM reactions WHERE chat_jid = ?1 AND wa_id = ?2", params![jid, wa_id])?;
        Ok(c.execute("DELETE FROM messages WHERE chat_jid = ?1 AND wa_id = ?2", params![jid, wa_id])? > 0)
    })
}

/// Set (or, with an empty emoji, remove) one person's reaction to a message.
pub fn set_reaction(jid: &str, wa_id: &str, reactor: &str, emoji: &str) -> Result<()> {
    with(|c| {
        if emoji.is_empty() {
            c.execute("DELETE FROM reactions WHERE chat_jid = ?1 AND wa_id = ?2 AND reactor = ?3", params![jid, wa_id, reactor])?;
        } else {
            c.execute(
                "INSERT INTO reactions(chat_jid, wa_id, reactor, emoji) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(chat_jid, wa_id, reactor) DO UPDATE SET emoji = excluded.emoji",
                params![jid, wa_id, reactor, emoji],
            )?;
        }
        Ok(())
    })
}

/// All reactions in one chat as (message id, reactor, emoji).
pub fn reactions_for(jid: &str) -> Result<Vec<(String, String, String)>> {
    with(|c| {
        let mut st = c.prepare_cached("SELECT wa_id, reactor, emoji FROM reactions WHERE chat_jid = ?1 ORDER BY rowid")?;
        let rows = st.query_map(params![jid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect()
    })
}

/// Record that one of our messages was delivered (2) or read (3). Never lowers an existing level.
pub fn set_receipt(chat: &str, id: &str, level: i64) -> Result<()> {
    with(|c| {
        c.execute(
            "INSERT INTO receipts(chat_jid, wa_id, level) VALUES (?1, ?2, ?3) ON CONFLICT(chat_jid, wa_id) DO UPDATE SET level = MAX(level, ?3)",
            params![chat, id, level],
        )?;
        Ok(())
    })
}

/// Delivery levels of the messages of one chat: message id -> 2 delivered / 3 read.
pub fn receipts_for(chat: &str) -> Result<std::collections::HashMap<String, i64>> {
    with(|c| {
        let mut st = c.prepare_cached("SELECT wa_id, level FROM receipts WHERE chat_jid = ?1")?;
        let rows = st.query_map(params![chat], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        rows.collect()
    })
}

/// Starred messages across all chats, newest first: (chat jid, chat name, message).
pub fn starred_messages(limit: usize) -> Result<Vec<(String, String, StoredMsg)>> {
    with(|c| {
        let sql = format!(
            "SELECT m.chat_jid, c.name, m.ts, m.mine, m.sender, m.text, m.wa_id, m.sender_jid, m.starred, m.reply_id, m.reply_text, m.edited, m.deleted, m.forwarded
             FROM messages m JOIN chats c ON c.jid = m.chat_jid WHERE m.starred = 1 AND c.locked = 0 ORDER BY m.ts DESC LIMIT {limit}"
        );
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map([], |r| {
            let jid: String = r.get(0)?;
            let name: String = r.get(1)?;
            Ok((
                jid,
                name,
                StoredMsg {
                    ts: r.get(2)?, mine: r.get::<_, i64>(3)? != 0, sender: r.get(4)?, text: r.get(5)?, wa_id: r.get(6)?,
                    sender_jid: r.get(7)?, starred: r.get::<_, i64>(8)? != 0, reply_id: r.get(9)?, reply_text: r.get(10)?,
                    edited: r.get::<_, i64>(11)? != 0, deleted: r.get::<_, i64>(12)? != 0, forwarded: r.get::<_, i64>(13)? != 0,
                },
            ))
        })?;
        rows.collect()
    })
}

/// Remember a saved contact name (from the phone's address book) and apply it to the chat now.
/// The name wins over the push name the contact chose for themselves, now and for later messages.
pub fn set_contact(jid: &str, name: &str) -> Result<()> {
    if name.trim().is_empty() {
        return Ok(());
    }
    with(|c| {
        c.execute("INSERT INTO contacts(jid, name) VALUES (?1, ?2) ON CONFLICT(jid) DO UPDATE SET name = ?2", params![jid, name])?;
        c.execute("UPDATE chats SET name = ?2 WHERE jid = ?1 AND name != ?2", params![jid, name])?;
        Ok(())
    })
}

/// Every known contact name as (jid, name).
pub fn all_contacts() -> Result<Vec<(String, String)>> {
    with(|c| {
        let mut st = c.prepare("SELECT jid, name FROM contacts WHERE name != ''")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    })
}

/// Per-chat flags that sync through WhatsApp app state.
#[derive(Clone, Copy, Debug)]
pub enum ChatFlag {
    Pinned,
    Archived,
    Favorite,
    MarkedUnread,
    Locked,
}

pub fn set_chat_flag(jid: &str, flag: ChatFlag, on: bool) -> Result<()> {
    let col = match flag {
        ChatFlag::Pinned => "pinned",
        ChatFlag::Archived => "archived",
        ChatFlag::Favorite => "favorite",
        ChatFlag::MarkedUnread => "marked_unread",
        ChatFlag::Locked => "locked",
    };
    with(|c| {
        c.execute(&format!("INSERT INTO chats(jid, {col}) VALUES (?1, ?2) ON CONFLICT(jid) DO UPDATE SET {col} = ?2"), params![jid, on as i64])?;
        Ok(())
    })
}

/// 0 = unmute, -1 = muted indefinitely, otherwise the end time in ms.
pub fn set_mute(jid: &str, mute_until: i64) -> Result<()> {
    with(|c| {
        c.execute("INSERT INTO chats(jid, mute_until) VALUES (?1, ?2) ON CONFLICT(jid) DO UPDATE SET mute_until = ?2", params![jid, mute_until])?;
        Ok(())
    })
}

/// The whole account has one favorites list; replace the flag on every chat from it.
pub fn set_favorites(jids: &[String]) -> Result<()> {
    with(|c| {
        c.execute_batch("BEGIN")?;
        let r = (|| -> Result<()> {
            c.execute("UPDATE chats SET favorite = 0", [])?;
            for j in jids {
                c.execute("INSERT INTO chats(jid, favorite) VALUES (?1, 1) ON CONFLICT(jid) DO UPDATE SET favorite = 1", params![j])?;
            }
            Ok(())
        })();
        match r {
            Ok(()) => c.execute_batch("COMMIT"),
            Err(e) => {
                let _ = c.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    })
}

/// The newest `limit` messages of a chat, returned oldest-first.
pub fn recent_messages(jid: &str, limit: usize) -> Result<Vec<StoredMsg>> {
    with(|c| {
        let mut st = c.prepare_cached(
            "SELECT ts, mine, sender, text, wa_id, sender_jid, starred, reply_id, reply_text, edited, deleted, forwarded FROM messages WHERE chat_jid = ?1 ORDER BY ts DESC, id DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![jid, limit as i64], row_to_msg)?;
        let mut v: Vec<StoredMsg> = rows.collect::<Result<_>>()?;
        v.reverse();
        Ok(v)
    })
}

/// Up to `limit` messages stored before the given one (the oldest the caller shows), oldest-first.
/// `oldest_wa_id` pins down the exact row when several messages share the timestamp.
pub fn older_messages(jid: &str, oldest_ts: i64, oldest_wa_id: Option<&str>, limit: usize) -> Result<Vec<StoredMsg>> {
    with(|c| {
        let oldest_row: Option<i64> = match oldest_wa_id {
            Some(id) => c
                .query_row("SELECT id FROM messages WHERE chat_jid = ?1 AND wa_id = ?2", params![jid, id], |r| r.get(0))
                .ok(),
            None => None,
        };
        // Rows with the same timestamp are ordered by id; without a known row, only strictly older ones count.
        let sql = format!(
            "SELECT {MSG_COLS} FROM messages WHERE chat_jid = ?1 AND (ts < ?2 OR (ts = ?2 AND id < ?3)) ORDER BY ts DESC, id DESC LIMIT ?4"
        );
        let mut st = c.prepare_cached(&sql)?;
        let rows = st.query_map(params![jid, oldest_ts, oldest_row.unwrap_or(i64::MIN), limit as i64], row_to_msg)?;
        let mut v: Vec<StoredMsg> = rows.collect::<Result<_>>()?;
        v.reverse();
        Ok(v)
    })
}

/// Turn free user input into a safe FTS5 prefix query: each word is quoted
/// (so operators and punctuation cannot break the syntax) and gets a `*`.
pub fn fts_query(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split_whitespace()
        .map(|w| w.chars().filter(|c| c.is_alphanumeric()).collect::<String>())
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect();
    if terms.is_empty() { None } else { Some(terms.join(" ")) }
}

/// Full-text search across all messages, newest first.
pub fn search(input: &str, limit: usize) -> Result<Vec<SearchHit>> {
    let Some(q) = fts_query(input) else { return Ok(vec![]) };
    with(|c| {
        let mut st = c.prepare_cached(
            "SELECT m.chat_jid, c.name, snippet(messages_fts, 0, '[', ']', '…', 10)
             FROM messages_fts
             JOIN messages m ON m.id = messages_fts.rowid
             JOIN chats c ON c.jid = m.chat_jid
             WHERE messages_fts MATCH ?1 AND c.locked = 0
             ORDER BY m.ts DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![q, limit as i64], |r| {
            Ok(SearchHit { jid: r.get(0)?, name: r.get(1)?, snippet: r.get(2)? })
        })?;
        rows.collect()
    })
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(o) => {
                    out.push('\\');
                    out.push(o);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// One-time import of the old tab-separated history file. The file is renamed
/// afterwards so it is never imported twice. Returns the number of messages imported.
pub fn import_legacy_tsv(path: &Path) -> Result<usize> {
    let Ok(data) = std::fs::read_to_string(path) else { return Ok(0) };
    let mut by_chat: Vec<(String, String, Vec<StoredMsg>)> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = Default::default();
    for line in data.lines() {
        let f: Vec<&str> = line.splitn(6, '\t').collect();
        if f.len() != 6 {
            continue;
        }
        let (jid, name) = (unescape(f[0]), unescape(f[1]));
        let msg = StoredMsg { mine: f[2] == "1", ts: f[3].parse().unwrap_or(0), sender: unescape(f[4]), text: unescape(f[5]), wa_id: None, ..Default::default() };
        let i = *index.entry(jid.clone()).or_insert_with(|| {
            by_chat.push((jid.clone(), String::new(), vec![]));
            by_chat.len() - 1
        });
        if !name.is_empty() {
            by_chat[i].1 = name;
        }
        by_chat[i].2.push(msg);
    }
    let n = add_batch(&by_chat)?;
    let _ = std::fs::rename(path, path.with_extension("tsv.imported"));
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() {
        // Tests share one process-wide connection; open an in-memory-like temp file once.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let p = std::env::temp_dir().join(format!("whatsrust_test_{}.db", std::process::id()));
            let _ = std::fs::remove_file(&p);
            open(&p).expect("open db");
        });
    }

    fn msg(ts: i64, mine: bool, text: &str) -> StoredMsg {
        StoredMsg { ts, mine, sender: String::new(), text: text.into(), wa_id: None, ..Default::default() }
    }

    #[test]
    fn receipts_only_go_up() {
        fresh();
        set_receipt("rc@lid", "A1", 3).unwrap();
        set_receipt("rc@lid", "A1", 2).unwrap();
        set_receipt("rc@lid", "A2", 2).unwrap();
        let m = receipts_for("rc@lid").unwrap();
        assert_eq!(m.get("A1"), Some(&3));
        assert_eq!(m.get("A2"), Some(&2));
    }

    #[test]
    fn fts_query_is_safe() {
        assert_eq!(fts_query("hello world").as_deref(), Some("\"hello\"* \"world\"*"));
        assert_eq!(fts_query("a\"b OR (c)").as_deref(), Some("\"ab\"* \"OR\"* \"c\"*"));
        assert_eq!(fts_query("  ** "), None);
    }

    #[test]
    fn alias_merge_folds_pn_chat_into_lid_chat() {
        fresh();
        add_message("111222@s.whatsapp.net", "+111222", &msg(1, false, "from pn side")).unwrap();
        add_message("999888@lid", "Alice", &msg(2, false, "from lid side")).unwrap();
        set_unread("111222@s.whatsapp.net", 2).unwrap();
        assert_eq!(add_aliases(&[("111222".into(), "999888".into())]).unwrap(), 1);
        assert_eq!(add_aliases(&[("111222".into(), "999888".into())]).unwrap(), 0, "unchanged alias is not re-counted");
        // Tests share one database and run in parallel, so assert on end state, not on counts.
        merge_alias_chats().unwrap();

        let chats = load_chats().unwrap();
        assert!(chats.iter().all(|c| c.jid != "111222@s.whatsapp.net"), "pn chat must be gone");
        let c = chats.iter().find(|c| c.jid == "999888@lid").unwrap();
        assert_eq!(c.name, "Alice");
        assert_eq!(c.unread, 2);
        assert_eq!(recent_messages("999888@lid", 10).unwrap().len(), 2);
        merge_alias_chats().unwrap(); // running again must not change the result
        assert_eq!(recent_messages("999888@lid", 10).unwrap().len(), 2);
    }

    /// Regression: "+910000000002" and "Test Contact" were two chats for one person.
    /// The library's own phone<->LID table must be importable and drive the merge.
    #[test]
    fn session_table_seeds_aliases_and_merges_duplicate_chat() {
        fresh();
        let sess = std::env::temp_dir().join(format!("whatsrust_sess_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&sess);
        {
            let c = Connection::open(&sess).unwrap();
            c.execute_batch(
                "CREATE TABLE lid_pn_mapping (lid TEXT, phone_number TEXT, created_at INTEGER, learning_source TEXT, updated_at INTEGER, device_id INTEGER);
                 INSERT INTO lid_pn_mapping VALUES ('555000111', '919900112233', 0, 'other', 0, 1);",
            )
            .unwrap();
        }
        add_message("919900112233@s.whatsapp.net", "+919900112233", &msg(1, false, "hi from number")).unwrap();
        add_message("555000111@lid", "Priya", &msg(2, false, "hi from lid")).unwrap();

        assert_eq!(import_session_aliases(&sess).unwrap(), 1);
        assert_eq!(import_session_aliases(&sess).unwrap(), 0, "re-import is idempotent");
        merge_alias_chats().unwrap();

        let chats = load_chats().unwrap();
        assert!(chats.iter().all(|c| c.jid != "919900112233@s.whatsapp.net"));
        assert_eq!(chats.iter().find(|c| c.jid == "555000111@lid").unwrap().name, "Priya");
        assert_eq!(recent_messages("555000111@lid", 10).unwrap().len(), 2);
    }

    #[test]
    fn import_tolerates_missing_file_or_table() {
        let nothing = std::env::temp_dir().join("whatsrust_definitely_missing.db");
        let _ = std::fs::remove_file(&nothing);
        assert_eq!(import_session_aliases(&nothing).unwrap(), 0);
        let empty = std::env::temp_dir().join(format!("whatsrust_empty_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&empty);
        Connection::open(&empty).unwrap().execute_batch("CREATE TABLE other(x)").unwrap();
        assert_eq!(import_session_aliases(&empty).unwrap(), 0);
    }

    fn idmsg(ts: i64, sender: &str, text: &str, id: &str) -> StoredMsg {
        StoredMsg { ts, mine: false, sender: sender.into(), text: text.into(), wa_id: Some(id.into()), ..Default::default() }
    }

    /// Two members saying the same thing in the same second are two messages; a replay is not.
    #[test]
    fn dedup_is_by_message_id() {
        fresh();
        let j = "idtest@g.us";
        assert!(add_message(j, "G", &idmsg(500, "Ann", "ok", "A1")).unwrap());
        assert!(add_message(j, "", &idmsg(500, "Bob", "ok", "B1")).unwrap(), "same text+second, different id: kept");
        assert!(!add_message(j, "", &idmsg(500, "Ann", "ok", "A1")).unwrap(), "same id: dropped");
        assert!(!add_message(j, "", &idmsg(777, "Ann", "ok", "A1")).unwrap(), "same id, different ts: still dropped");
        assert_eq!(recent_messages(j, 10).unwrap().len(), 2);
    }

    /// A row saved before ids existed is adopted by the replay that carries its id.
    #[test]
    fn id_less_row_is_adopted_not_duplicated() {
        fresh();
        let j = "adopt@s.whatsapp.net";
        add_message(j, "X", &msg(900, true, "hello")).unwrap();
        let replay = StoredMsg { ts: 901, mine: true, sender: String::new(), text: "hello".into(), wa_id: Some("Z9".into()), ..Default::default() };
        assert!(!add_message(j, "", &replay).unwrap());
        assert_eq!(recent_messages(j, 10).unwrap().len(), 1);
        assert_eq!(recent_messages(j, 10).unwrap()[0].wa_id.as_deref(), Some("Z9"));
    }

    #[test]
    fn failed_sends_persist_until_removed() {
        fresh();
        let f = Failed { jid: "outbox@g.us".into(), ts: 42, text: "not delivered".into(), reply: Some(("R1".into(), Some("9@lid".into()), "quoted".into())), forwarded: true };
        add_failed(&f).unwrap();
        add_failed(&f).unwrap();
        let all = load_failed().unwrap();
        let mine: Vec<_> = all.iter().filter(|x| x.jid == "outbox@g.us").collect();
        assert_eq!(mine.len(), 1, "no duplicate outbox rows");
        assert_eq!(mine[0], &f, "the reply target survives with the failed message");
        remove_failed("outbox@g.us", 42, "not delivered").unwrap();
        assert!(load_failed().unwrap().iter().all(|x| x.jid != "outbox@g.us"));
    }

    #[test]
    fn message_state_star_edit_delete_reactions() {
        fresh();
        let j = "state1@g.us";
        let m = StoredMsg {
            ts: 3000, mine: false, sender: "Ann".into(), text: "original".into(), wa_id: Some("S1".into()),
            sender_jid: Some("111@lid".into()), reply_id: Some("Q0".into()), reply_text: Some("quoted".into()), ..Default::default()
        };
        add_message(j, "State", &m).unwrap();
        let got = get_message(j, "S1").unwrap().unwrap();
        assert_eq!(got.sender_jid.as_deref(), Some("111@lid"));
        assert_eq!(got.reply_text.as_deref(), Some("quoted"));
        assert!(!got.starred && !got.edited && !got.deleted);

        assert!(set_starred(j, "S1", true).unwrap());
        assert!(starred_messages(50).unwrap().iter().any(|(jid, _, m)| jid == j && m.text == "original"));
        assert!(!set_starred(j, "nope", true).unwrap(), "unknown id changes nothing");
        set_starred(j, "S1", false).unwrap();
        assert!(!get_message(j, "S1").unwrap().unwrap().starred);

        set_reaction(j, "S1", "me", "\u{1F44D}").unwrap();
        set_reaction(j, "S1", "111@lid", "\u{2764}").unwrap();
        set_reaction(j, "S1", "me", "\u{1F602}").unwrap(); // changing replaces, not adds
        let r = reactions_for(j).unwrap();
        assert_eq!(r.len(), 2);
        assert!(r.iter().any(|x| x.1 == "me" && x.2 == "\u{1F602}"));
        set_reaction(j, "S1", "me", "").unwrap();
        assert_eq!(reactions_for(j).unwrap().len(), 1, "empty emoji removes the reaction");

        assert!(set_edited(j, "S1", "fixed text").unwrap());
        let e = get_message(j, "S1").unwrap().unwrap();
        assert!(e.edited && e.text == "fixed text");
        assert!(search("fixed", 5).unwrap().iter().any(|h| h.jid == j), "FTS follows the edit");

        assert!(set_deleted(j, "S1").unwrap());
        let d = get_message(j, "S1").unwrap().unwrap();
        assert!(d.deleted && d.text.is_empty());
        assert!(reactions_for(j).unwrap().is_empty());
        assert!(delete_message(j, "S1").unwrap());
        assert!(get_message(j, "S1").unwrap().is_none());
    }

    #[test]
    fn chat_flags_persist() {
        fresh();
        let j = "flags1@lid";
        add_message(j, "Flags", &msg(1, false, "x")).unwrap();
        set_chat_flag(j, ChatFlag::Pinned, true).unwrap();
        set_chat_flag(j, ChatFlag::Archived, true).unwrap();
        set_chat_flag(j, ChatFlag::MarkedUnread, true).unwrap();
        set_mute(j, -1).unwrap();
        set_favorites(&[j.to_string()]).unwrap();
        let c = load_chats().unwrap().into_iter().find(|c| c.jid == j).unwrap();
        assert!(c.pinned && c.archived && c.marked_unread && c.favorite);
        assert_eq!(c.mute_until, -1);
        set_chat_flag(j, ChatFlag::Pinned, false).unwrap();
        set_mute(j, 0).unwrap();
        set_favorites(&[]).unwrap();
        let c = load_chats().unwrap().into_iter().find(|c| c.jid == j).unwrap();
        assert!(!c.pinned && !c.favorite && c.mute_until == 0 && c.archived);
    }

    #[test]
    fn media_is_recorded_once_and_follows_alias_merge() {
        fresh();
        let (pn, lid) = ("5550002@s.whatsapp.net", "7770002@lid");
        add_message(pn, "P", &idmsg(1, "", "[Photo]", "W1")).unwrap();
        put_media(pn, "W1", "photo", &[1, 2, 3], Some("t.jpg")).unwrap();
        put_media(pn, "W1", "document", &[9], None).unwrap();
        set_media_path(pn, "W1", "C:/x/W1.jpg").unwrap();
        let rows = media_for_chat(pn).unwrap();
        assert_eq!(rows, vec![MediaRow { wa_id: "W1".into(), kind: "photo".into(), thumb: Some("t.jpg".into()), path: Some("C:/x/W1.jpg".into()) }]);
        assert_eq!(media_meta(pn, "W1").unwrap(), Some(("photo".to_string(), vec![1, 2, 3])));
        add_aliases(&[("5550002".into(), "7770002".into())]).unwrap();
        merge_alias_chats().unwrap();
        assert!(media_for_chat(pn).unwrap().is_empty());
        assert_eq!(media_for_chat(lid).unwrap().len(), 1);
        assert_eq!(media_meta(lid, "nope").unwrap(), None);
        let l = media_listing(lid, 10).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].text, "[Photo]");
    }

    #[test]
    fn older_messages_page_back_without_gaps_or_repeats() {
        fresh();
        let j = "older1@lid";
        for i in 0..25 {
            // five messages share each timestamp to exercise the tie-break
            add_message(j, "O", &idmsg(1000 + i / 5, "", &format!("m{i:02}"), &format!("OID{i:02}"))).unwrap();
        }
        let newest = recent_messages(j, 8).unwrap();
        assert_eq!(newest.first().unwrap().text, "m17");
        let first = newest.first().unwrap();
        let page1 = older_messages(j, first.ts, first.wa_id.as_deref(), 8).unwrap();
        assert_eq!(page1.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["m09", "m10", "m11", "m12", "m13", "m14", "m15", "m16"]);
        let page2 = older_messages(j, page1[0].ts, page1[0].wa_id.as_deref(), 8).unwrap();
        assert_eq!(page2.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["m01", "m02", "m03", "m04", "m05", "m06", "m07", "m08"]);
        let page3 = older_messages(j, page2[0].ts, page2[0].wa_id.as_deref(), 8).unwrap();
        assert_eq!(page3.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["m00"]);
        assert!(older_messages(j, page3[0].ts, page3[0].wa_id.as_deref(), 8).unwrap().is_empty());
    }

    #[test]
    fn link_messages_finds_only_urls() {
        fresh();
        let j = "links1@lid";
        add_message(j, "L", &idmsg(1, "", "no link here", "A")).unwrap();
        add_message(j, "L", &idmsg(2, "", "see https://example.com/x now", "B")).unwrap();
        let l = link_messages(j, 10).unwrap();
        assert_eq!(l.len(), 1);
        assert!(l[0].1.contains("example.com"));
    }

    #[test]
    fn contact_name_beats_push_name_and_locked_chats_leave_search() {
        fresh();
        let j = "9990001@lid";
        add_message(j, "PushName", &idmsg(1, "", "secretword hello", "C1")).unwrap();
        set_contact(j, "Saved Name").unwrap();
        assert_eq!(load_chats().unwrap().into_iter().find(|c| c.jid == j).unwrap().name, "Saved Name");
        // a later message carrying the push name must not replace the saved name
        add_message(j, "PushName", &idmsg(2, "", "another", "C2")).unwrap();
        rename_chat(j, "PushName").unwrap();
        assert_eq!(load_chats().unwrap().into_iter().find(|c| c.jid == j).unwrap().name, "Saved Name");
        // a chat created after the contact is known starts with the saved name
        set_contact("9990002@lid", "Early Contact").unwrap();
        add_message("9990002@lid", "Other", &idmsg(3, "", "x", "C3")).unwrap();
        assert_eq!(load_chats().unwrap().into_iter().find(|c| c.jid == "9990002@lid").unwrap().name, "Early Contact");
        assert_eq!(set_contact(j, "  ").is_ok(), true, "blank names are ignored");
        assert!(all_contacts().unwrap().iter().any(|(k, n)| k == j && n == "Saved Name"));

        assert!(!search("secretword", 10).unwrap().is_empty());
        set_chat_flag(j, ChatFlag::Locked, true).unwrap();
        assert!(search("secretword", 10).unwrap().is_empty(), "locked chats are not searchable");
        assert!(load_chats().unwrap().into_iter().find(|c| c.jid == j).unwrap().locked);
    }

    #[test]
    fn alias_merge_keeps_flags_from_both_chats() {
        fresh();
        let (pn, lid) = ("5550001@s.whatsapp.net", "7770001@lid");
        add_message(pn, "Person", &msg(1, false, "a")).unwrap();
        add_message(lid, "Person", &msg(2, false, "b")).unwrap();
        set_chat_flag(pn, ChatFlag::Pinned, true).unwrap();
        set_chat_flag(lid, ChatFlag::Archived, true).unwrap();
        set_mute(pn, -1).unwrap();
        add_aliases(&[("5550001".into(), "7770001".into())]).unwrap();
        merge_alias_chats().unwrap(); // shared test DB: another test may merge first, so assert on state only
        let chats = load_chats().unwrap();
        assert!(chats.iter().all(|c| c.jid != pn));
        let c = chats.into_iter().find(|c| c.jid == lid).unwrap();
        assert!(c.pinned && c.archived);
        assert_eq!(c.mute_until, -1);
    }

    #[test]
    fn insert_dedup_paginate_and_search() {
        fresh();
        assert!(add_message("t1@g.us", "Test group", &msg(10, false, "meeting at noon")).unwrap());
        assert!(!add_message("t1@g.us", "", &msg(10, false, "meeting at noon")).unwrap(), "duplicate must be ignored");
        for i in 0..5 {
            add_message("t1@g.us", "", &msg(100 + i, i % 2 == 0, &format!("filler {i}"))).unwrap();
        }
        let recent = recent_messages("t1@g.us", 3).unwrap();
        assert_eq!(recent.len(), 3);
        assert!(recent[0].ts < recent[2].ts, "oldest first");
        assert_eq!(recent[2].text, "filler 4");

        let hits = search("meet", 10).unwrap();
        assert!(hits.iter().any(|h| h.jid == "t1@g.us" && h.name == "Test group"));
        assert!(search("zzzznotthere", 10).unwrap().is_empty());

        let chats = load_chats().unwrap();
        let c = chats.iter().find(|c| c.jid == "t1@g.us").unwrap();
        assert_eq!(c.last_text, "filler 4");
        assert!(c.last_mine, "filler 4 was sent by us, so the preview must say so");
        assert_eq!(c.name, "Test group");
    }
}
