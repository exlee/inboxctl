//! Synchronization bookkeeping: IMAP watermarks, absent-message removal, JMAP
//! and POP3 id aliases.

use super::*;

type JmapCheckpoint = (String, Option<String>);

impl EmailStore {
    /// Last sync position for a folder: the newest UIDVALIDITY seen and the
    /// lowest/highest UIDs stored under it. `None` if the folder was never
    /// synced. Both bounds are needed so a sync can backfill stores created
    /// when only a recent window was downloaded.
    pub fn sync_state(
        &self,
        account: &str,
        folder: &str,
    ) -> Result<Option<StoredSyncState>, Box<dyn Error>> {
        let row = self
            .conn
            .query_row(
                "SELECT uidvalidity, MIN(imap_uid), MAX(imap_uid) FROM messages
                 WHERE account = ?1 AND imap_folder = ?2
                   AND uidvalidity IS NOT NULL AND imap_uid IS NOT NULL
                 GROUP BY uidvalidity
                 ORDER BY uidvalidity DESC LIMIT 1",
                params![account, folder],
                |row| {
                    Ok(StoredSyncState {
                        uidvalidity: row.get(0)?,
                        min_uid: row.get(1)?,
                        max_uid: row.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Last CONDSTORE snapshot recorded for this incarnation of a mailbox.
    pub fn highest_modseq(
        &self,
        account: &str,
        folder: &str,
        uidvalidity: u32,
    ) -> Result<Option<u64>, Box<dyn Error>> {
        let value = self
            .conn
            .query_row(
                "SELECT highest_modseq FROM imap_sync_state
                 WHERE account = ?1 AND path = ?2 AND uidvalidity = ?3",
                params![account, folder, uidvalidity],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .and_then(|value| u64::try_from(value).ok());
        Ok(value)
    }

    /// Records the completed CONDSTORE snapshot for a mailbox.
    pub fn set_highest_modseq(
        &mut self,
        account: &str,
        folder: &str,
        uidvalidity: u32,
        highest_modseq: u64,
    ) -> Result<(), Box<dyn Error>> {
        let highest_modseq = i64::try_from(highest_modseq)
            .map_err(|_| "server mod-sequence exceeds SQLite integer range")?;
        self.conn.execute(
            "INSERT INTO imap_sync_state (account, path, uidvalidity, highest_modseq)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account, path) DO UPDATE SET
                 uidvalidity = excluded.uidvalidity,
                 highest_modseq = excluded.highest_modseq",
            params![account, folder, uidvalidity, highest_modseq],
        )?;
        Ok(())
    }

    /// Rows stored for a synchronized folder, across all UIDVALIDITY
    /// incarnations. Placeholders of locally moved messages (no UID yet)
    /// are excluded — they have no server counterpart to compare against.
    pub fn count_synced_messages(
        &self,
        account: &str,
        folder: &str,
    ) -> Result<u64, Box<dyn Error>> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM messages
             WHERE account = ?1 AND imap_folder = ?2 AND imap_uid IS NOT NULL",
            params![account, folder],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }

    /// Removes a folder's rows whose messages no longer exist on the server:
    /// UIDs inside `window` absent from `live_uids`, and leftovers of older
    /// UIDVALIDITY incarnations wherever they sit. Placeholders of locally
    /// moved messages are kept — the target folder's sync resolves them.
    /// Deletes the inventory no longer lists a message for are settled.
    /// Returns the number removed.
    ///
    /// `window` is the inclusive UID range `live_uids` was taken over, and
    /// bounding the delete to it is what lets two passes read one folder at
    /// once: the backfill pass writes rows below the range the latest pass
    /// asked the server about, and those rows are not evidence of anything
    /// this inventory saw.
    pub fn remove_absent_messages(
        &mut self,
        account: &str,
        folder: &str,
        uidvalidity: u32,
        window: (u32, u32),
        live_uids: &[u32],
    ) -> Result<u64, Box<dyn Error>> {
        let tx = self.write_transaction()?;
        fill_temp(
            &tx,
            "CREATE TEMP TABLE IF NOT EXISTS live_uids (uid INTEGER PRIMARY KEY);
             DELETE FROM live_uids;",
            "INSERT OR IGNORE INTO live_uids (uid) VALUES (?1)",
            live_uids,
        )?;
        let (first, last) = window;
        let removed = tx.execute(
            "DELETE FROM messages
             WHERE account = ?1 AND imap_folder = ?2 AND imap_uid IS NOT NULL
               AND (uidvalidity != ?3
                    OR (imap_uid BETWEEN ?4 AND ?5
                        AND imap_uid NOT IN (SELECT uid FROM live_uids)))",
            params![account, folder, uidvalidity, first, last],
        )? as u64;
        // A delete the server no longer lists the message for is done.
        absent_from_folder(&tx, account, folder, uidvalidity, window)?;
        tx.execute("DELETE FROM live_uids", [])?;
        tx.commit()?;
        Ok(removed)
    }

    /// Purges an account's rows filed under folders the sync no longer
    /// covers — ignored by configuration or deleted on the server.
    ///
    /// A row whose move the server has not been sent, or was sent within
    /// the grace window, stays: the row carries the open move, and purging
    /// it would leave the message where the server has it, to be fetched
    /// back as new mail. Past that it goes, UID or not: no sync will ever
    /// replace a UID-less copy with the server's, so it would sit in an
    /// ignored Trash or Archive for good. The store's own drafts carry no
    /// UID either, and are kept.
    ///
    /// Deletion is chunked so the first purge of a large folder does not
    /// hold one giant write transaction (bodies cascade along).
    pub fn remove_messages_outside_folders(
        &mut self,
        account: &str,
        kept: &[String],
    ) -> Result<u64, Box<dyn Error>> {
        let settled_before = self.settled_before();
        fill_temp(
            &self.conn,
            "CREATE TEMP TABLE IF NOT EXISTS kept_folders (path TEXT PRIMARY KEY);
             DELETE FROM kept_folders;",
            "INSERT OR IGNORE INTO kept_folders (path) VALUES (?1)",
            kept,
        )?;
        let mut removed = 0u64;
        loop {
            let tx = self.write_transaction()?;
            let chunk = tx.execute(
                "DELETE FROM messages WHERE id IN (
                     SELECT id FROM messages
                     WHERE account = ?1 AND imap_folder IS NOT NULL
                       AND imap_folder NOT IN (SELECT path FROM kept_folders)
                       AND NOT EXISTS (SELECT 1 FROM message_events e
                                       WHERE e.message_id = messages.id AND e.kind = 'move'
                                         AND (e.pushed_rev != e.rev OR e.touched_at > ?2))
                       AND (imap_uid IS NOT NULL OR (flags & 8) = 0)
                     LIMIT 500)",
                params![account, settled_before],
            )? as u64;
            tx.commit()?;
            removed += chunk;
            if chunk < 500 {
                break;
            }
        }
        self.conn.execute("DELETE FROM kept_folders", [])?;
        Ok(removed)
    }

    /// Returns the numeric alias of a JMAP email id, allocating the next
    /// per-account value on first sight. The alias is stored as `imap_uid`
    /// under `JMAP_UIDVALIDITY`, so every IMAP-shaped query and index works
    /// unchanged for JMAP accounts.
    pub fn jmap_uid(&mut self, account: &str, email_id: &str) -> Result<u32, Box<dyn Error>> {
        self.alias_uid(&JMAP_IDS, account, email_id)
    }

    /// The alias of a JMAP email id, without allocating.
    pub fn jmap_known_uid(
        &self,
        account: &str,
        email_id: &str,
    ) -> Result<Option<u32>, Box<dyn Error>> {
        self.known_alias(&JMAP_IDS, account, email_id)
    }

    /// The JMAP email id behind an alias, for pushing local changes upstream.
    pub fn jmap_email_id(
        &self,
        account: &str,
        uid: u32,
    ) -> Result<Option<String>, Box<dyn Error>> {
        self.aliased_id(&JMAP_IDS, account, uid)
    }

    /// Returns the numeric alias of a POP3 UIDL, allocating the next
    /// per-account value on first sight. The alias is stored as `imap_uid`
    /// under [`crate::sync::pop3::POP3_UIDVALIDITY`], so every IMAP-shaped
    /// query and index works unchanged for POP3 accounts.
    pub fn pop3_uid(&mut self, account: &str, uidl: &str) -> Result<u32, Box<dyn Error>> {
        self.alias_uid(&POP3_IDS, account, uidl)
    }

    /// The alias of a POP3 UIDL, without allocating. `None` says the store
    /// has never held this message, which is what decides whether a pass
    /// downloads it.
    pub fn pop3_known_uid(
        &self,
        account: &str,
        uidl: &str,
    ) -> Result<Option<u32>, Box<dyn Error>> {
        self.known_alias(&POP3_IDS, account, uidl)
    }

    /// The UIDL behind an alias, for saying which server message a stored row
    /// came from.
    pub fn pop3_uidl(&self, account: &str, uid: u32) -> Result<Option<String>, Box<dyn Error>> {
        self.aliased_id(&POP3_IDS, account, uid)
    }

    /// The alias `table` holds for the server's `id`, allocating the next
    /// per-account value on first sight.
    fn alias_uid(
        &mut self,
        table: &AliasTable,
        account: &str,
        id: &str,
    ) -> Result<u32, Box<dyn Error>> {
        let tx = self.write_transaction()?;
        let existing = tx
            .query_row(table.uid_of, params![account, id], |row| row.get::<_, i64>(0))
            .optional()?;
        let uid = match existing {
            Some(uid) => uid,
            None => {
                let next: i64 = tx.query_row(table.next_uid, params![account], |row| row.get(0))?;
                tx.execute(table.insert, params![account, id, next])?;
                next
            }
        };
        tx.commit()?;
        Ok(u32::try_from(uid).map_err(|_| table.overflow)?)
    }

    /// The alias `table` holds for the server's `id`, without allocating.
    fn known_alias(
        &self,
        table: &AliasTable,
        account: &str,
        id: &str,
    ) -> Result<Option<u32>, Box<dyn Error>> {
        let uid = self
            .conn
            .query_row(table.uid_of, params![account, id], |row| row.get::<_, i64>(0))
            .optional()?;
        Ok(uid.map(|uid| uid as u32))
    }

    /// The server's id behind an alias in `table`.
    fn aliased_id(
        &self,
        table: &AliasTable,
        account: &str,
        uid: u32,
    ) -> Result<Option<String>, Box<dyn Error>> {
        let id = self
            .conn
            .query_row(table.id_of, params![account, uid], |row| row.get(0))
            .optional()?;
        Ok(id)
    }

    /// Last committed account-wide JMAP Email state token.
    pub fn jmap_state(&self, account: &str) -> Result<Option<String>, Box<dyn Error>> {
        Ok(self.jmap_checkpoint(account)?.map(|(state, _)| state))
    }

    pub(crate) fn jmap_checkpoint(
        &self, account: &str,
    ) -> Result<Option<JmapCheckpoint>, Box<dyn Error>> {
        let state = self
            .conn
            .query_row(
                "SELECT email_state, sync_after FROM jmap_sync_state WHERE account = ?1",
                params![account],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(state)
    }

    pub fn set_jmap_state(&mut self, account: &str, state: &str) -> Result<(), Box<dyn Error>> {
        self.set_jmap_checkpoint(account, state, None)
    }

    pub(crate) fn set_jmap_checkpoint(
        &mut self, account: &str, state: &str, sync_after: Option<String>,
    ) -> Result<(), Box<dyn Error>> {
        self.conn.execute(
            "INSERT INTO jmap_sync_state (account, email_state, sync_after) VALUES (?1, ?2, ?3)
             ON CONFLICT(account) DO UPDATE SET email_state = excluded.email_state,
                                               sync_after = excluded.sync_after",
            params![account, state, sync_after],
        )?;
        Ok(())
    }

    /// Applies a JMAP change to an already-stored message: current folder and
    /// server flags in one step. Returns `false` when the alias has no stored
    /// row yet (the caller then ingests it as a new message).
    ///
    /// The folder is resolved against a move the reader made, the same way
    /// flags are against their events: a move the server has not been seen
    /// to carry out keeps the row where the reader put it (the change set
    /// describes the server before the move reached it — often the very
    /// keyword the reader changed a moment earlier); a mailbox agreeing with
    /// the move retires it; a server that keeps contradicting a pushed move
    /// is pushed once more, then has the message moved back to it.
    pub fn apply_jmap_message_state(
        &mut self,
        account: &str,
        uidvalidity: u32,
        uid: u32,
        folder: &str,
        flags: MessageFlags,
    ) -> Result<bool, Box<dyn Error>> {
        let settled_before = self.settled_before();
        let tx = self.write_transaction()?;
        let found = tx
            .query_row(
                "SELECT id FROM messages WHERE account = ?1 AND uidvalidity = ?2 AND imap_uid = ?3",
                params![account, uidvalidity, uid],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let Some(id) = found else { return Ok(false) };
        let keep_folder = match resolve_folder_report(&tx, id, folder, settled_before)? {
            FolderReport::Applies => false,
            FolderReport::Held => true,
        };
        if keep_folder {
            tx.execute("UPDATE messages SET flags = ?2 WHERE id = ?1", params![id, flags_to_bits(flags)])?;
        } else {
            tx.execute(
                "UPDATE messages SET imap_folder = ?2, flags = ?3 WHERE id = ?1",
                params![id, folder, flags_to_bits(flags)],
            )?;
        }
        reconcile_flag_events(&tx, &[(id, flags)], settled_before)?;
        overlay_flag_events(&tx)?;
        // Both the folder and the flags feed rule predicates.
        enqueue_reclassify(&tx, [id])?;
        tx.commit()?;
        Ok(true)
    }

    /// Whether a move the reader made still speaks for where this JMAP
    /// email is, against a server that reports it only in mailboxes the
    /// sync ignores. While it does the row stays; once the move is settled
    /// either way the row goes with the report.
    pub fn jmap_move_held(
        &mut self,
        account: &str,
        uidvalidity: u32,
        email_id: &str,
    ) -> Result<bool, Box<dyn Error>> {
        let settled_before = self.settled_before();
        let tx = self.write_transaction()?;
        let found = tx
            .query_row(
                "SELECT m.id FROM messages m
                 WHERE m.account = ?1 AND m.uidvalidity = ?2
                   AND m.imap_uid IN (SELECT uid FROM jmap_ids WHERE account = ?1 AND email_id = ?3)",
                params![account, uidvalidity, email_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let Some(id) = found else { return Ok(false) };
        // A report of "somewhere ignored" agrees with a move into an ignored
        // folder and contradicts one into a synced folder alike: the row is
        // going either way once the move stops holding it.
        let held = matches!(resolve_folder_report(&tx, id, "", settled_before)?, FolderReport::Held);
        tx.commit()?;
        Ok(held)
    }

    /// Removes messages the JMAP server reports destroyed, including their
    /// alias rows. Unknown ids are ignored.
    pub fn delete_jmap_messages(
        &mut self,
        account: &str,
        uidvalidity: u32,
        email_ids: &[String],
    ) -> Result<u64, Box<dyn Error>> {
        let tx = self.write_transaction()?;
        let mut deleted = 0;
        {
            let mut delete_message = tx.prepare_cached(
                "DELETE FROM messages
                 WHERE account = ?1 AND uidvalidity = ?2 AND imap_uid IN (
                     SELECT uid FROM jmap_ids WHERE account = ?1 AND email_id = ?3
                 )",
            )?;
            let mut delete_alias = tx.prepare_cached(
                "DELETE FROM jmap_ids WHERE account = ?1 AND email_id = ?2",
            )?;
            for email_id in email_ids {
                deleted += delete_message.execute(params![
                    account,
                    uidvalidity,
                    email_id
                ])? as u64;
                delete_alias.execute(params![account, email_id])?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }
}

/// The statements over one alias table. JMAP and POP3 name their messages
/// with strings; each gets a table mapping those to the numbers stored as
/// `imap_uid`, and the two tables differ only in their names.
struct AliasTable {
    /// `(account, id)` to the alias.
    uid_of: &'static str,
    /// `(account, alias)` to the id.
    id_of: &'static str,
    /// The next unused alias of `account`.
    next_uid: &'static str,
    /// Records `(account, id, alias)`.
    insert: &'static str,
    /// What is reported when an alias no longer fits a UID.
    overflow: &'static str,
}

const JMAP_IDS: AliasTable = AliasTable {
    uid_of: "SELECT uid FROM jmap_ids WHERE account = ?1 AND email_id = ?2",
    id_of: "SELECT email_id FROM jmap_ids WHERE account = ?1 AND uid = ?2",
    next_uid: "SELECT COALESCE(MAX(uid), 0) + 1 FROM jmap_ids WHERE account = ?1",
    insert: "INSERT INTO jmap_ids (account, email_id, uid) VALUES (?1, ?2, ?3)",
    overflow: "JMAP uid alias exceeds u32",
};

const POP3_IDS: AliasTable = AliasTable {
    uid_of: "SELECT uid FROM pop3_ids WHERE account = ?1 AND uidl = ?2",
    id_of: "SELECT uidl FROM pop3_ids WHERE account = ?1 AND uid = ?2",
    next_uid: "SELECT COALESCE(MAX(uid), 0) + 1 FROM pop3_ids WHERE account = ?1",
    insert: "INSERT INTO pop3_ids (account, uidl, uid) VALUES (?1, ?2, ?3)",
    overflow: "POP3 uid alias exceeds u32",
};

#[cfg(test)]
mod tests {
    use super::*;

    /// Both alias tables number each account's messages from one, hand a
    /// known id its old number back, and read either way.
    #[test]
    fn alias_tables_allocate_per_account_and_read_back() {
        let mut store = EmailStore::open_rekeying(":memory:", &[]).expect("open");
        for table in [&JMAP_IDS, &POP3_IDS] {
            let first = store.alias_uid(table, "work", "a").unwrap();
            let second = store.alias_uid(table, "work", "b").unwrap();
            assert_ne!(first, second);
            assert_eq!(store.alias_uid(table, "work", "a").unwrap(), first);
            assert_eq!(store.alias_uid(table, "home", "b").unwrap(), first);
            assert_eq!(store.known_alias(table, "work", "b").unwrap(), Some(second));
            assert_eq!(store.known_alias(table, "work", "c").unwrap(), None);
            assert_eq!(store.aliased_id(table, "work", second).unwrap().as_deref(), Some("b"));
            assert_eq!(store.aliased_id(table, "home", second).unwrap(), None);
        }
    }

    /// The two tables are separate: a JMAP id is not a POP3 UIDL.
    #[test]
    fn an_alias_in_one_table_is_unknown_to_the_other() {
        let mut store = EmailStore::open_rekeying(":memory:", &[]).expect("open");
        store.jmap_uid("work", "a").unwrap();
        assert_eq!(store.pop3_known_uid("work", "a").unwrap(), None);
    }
}
