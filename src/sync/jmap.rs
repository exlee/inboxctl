//! Synchronization of one configured JMAP account into the local store.
//!
//! Unlike the IMAP path, JMAP change tracking is account-wide: after the
//! initial download, one `Email/changes` call yields every new, changed and
//! destroyed message across all mailboxes — no folder-by-folder passes.

use std::collections::HashMap;
use std::error::Error;

use crate::content::email::Account;
use crate::protocol::jmap_client::{self, EmailMeta, JmapClient};
use crate::store::{EmailStore, NewMessage};
use crate::sync::{self, FolderPlan, Push};
use crate::protocol::progress::SyncSummary;

/// The fixed `uidvalidity` under which JMAP messages are stored; their
/// `imap_uid` is the per-account alias of the JMAP email id.
pub const JMAP_UIDVALIDITY: u32 = 1;

/// Mailbox paths of an account keyed by JMAP mailbox id, with the ignored
/// ones already dropped.
struct MailboxMap {
    path_by_id: HashMap<String, String>,
    inbox_id: Option<String>,
}

impl MailboxMap {
    /// The folder a multi-mailbox email is stored under: its inbox placement
    /// wins, then the lexicographically first non-ignored path. `None` when
    /// every placement is ignored.
    fn primary_folder(&self, meta: &EmailMeta) -> Option<&str> {
        if let Some(inbox_id) = &self.inbox_id
            && meta.mailbox_ids.contains(inbox_id) {
                return self.path_by_id.get(inbox_id).map(String::as_str);
            }
        meta.mailbox_ids
            .iter()
            .filter_map(|id| self.path_by_id.get(id))
            .min()
            .map(String::as_str)
    }
}

/// Synchronizes a JMAP account, reporting cumulative progress after each
/// committed batch. The first call downloads everything; later calls apply
/// one account-wide `Email/changes` delta.
pub fn sync_account(
    store: &mut EmailStore,
    account: &Account,
    client: &JmapClient,
    mut on_progress: impl FnMut(SyncSummary) -> Result<(), Box<dyn Error>>,
) -> Result<SyncSummary, Box<dyn Error>> {
    let mailboxes = client.list_mailboxes()?;
    let plan = FolderPlan::of(account, mailboxes.iter().map(|mailbox| mailbox.path.clone()));
    let kept: Vec<_> =
        mailboxes.iter().filter(|mailbox| plan.synced.contains(&mailbox.path)).collect();
    if kept.is_empty() {
        return Err("all JMAP mailboxes are ignored or the account has none".into());
    }
    let purged = sync::register_folders(store, account, &plan, &[])?;
    if purged > 0 {
        crate::debug_log!("{}", crate::labels::diagnostics::purged_stored_message_s_from_ignored(purged));
    }
    // Everything the reader did reaches the server before changes are
    // fetched, in order — flags, moves, deletes — so the pass never re-files
    // a locally moved email under its old mailbox.
    push_events(store, account, client)?;

    let map = MailboxMap {
        path_by_id: kept
            .iter()
            .map(|mailbox| (mailbox.id.clone(), mailbox.path.clone()))
            .collect(),
        inbox_id: kept
            .iter()
            .find(|mailbox| mailbox.role.as_deref() == Some("inbox"))
            .map(|mailbox| mailbox.id.clone()),
    };

    let mut summary = SyncSummary {
        folders: plan.synced.len(),
        removed_messages: purged,
        ..SyncSummary::default()
    };
    on_progress(summary)?;

    let after = account.sync_after.map(|date| date.to_string());
    let mut enumerate = true;
    let mut next_state = None;
    if let Some((state, previous)) = store.jmap_checkpoint(&account.name)? {
        match client.email_changes(&state) {
            Ok(changes) => {
                // Replay pending changes even when widening the date range.
                enumerate = after < previous;
                next_state = Some(changes.new_state.clone());
                sync_delta(store, account, client, &map, changes, &mut summary, &mut on_progress)?;
            }
            // The server forgot this state (cannotCalculateChanges); the only
            // recovery is enumerating everything again.
            Err(error) if error.to_string().contains("cannotCalculateChanges") => {
                crate::debug_log!("{}", crate::labels::diagnostics::jmap_server_cannot_resume_from_stored(&account.name));
            }
            Err(error) => return Err(error),
        }
    }
    let state = match next_state {
        Some(state) => state,
        None => client.email_state()?,
    };
    if enumerate {
        sync_initial(store, account, client, &map, kept.len(), &mut summary, &mut on_progress)?;
    }
    store.set_jmap_checkpoint(&account.name, &state, after)?;

    // Applying the delta may have found the server contradicting a mark it
    // had already been sent — keywords fetched before the push landed, or a
    // server that dropped the change. The message keeps the state the user
    // gave it locally, so send that state again rather than leave the two
    // disagreeing until the next pass.
    if store.owes_push(&account.name)? {
        push_events(store, account, client)?;
    }

    summary.folders_done = summary.folders;
    sync::finish_pass(store, &mut summary, true, &mut on_progress)?;
    Ok(summary)
}

/// Enumerates every kept mailbox and downloads messages not yet stored. The
/// state token is taken before enumeration, so anything that changes during
/// the download is replayed by the next `Email/changes` pass.
fn sync_initial(
    store: &mut EmailStore,
    account: &Account,
    client: &JmapClient,
    map: &MailboxMap,
    mailbox_count: usize,
    summary: &mut SyncSummary,
    on_progress: &mut impl FnMut(SyncSummary) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    summary.full = true;
    crate::debug_log!("{}", crate::labels::diagnostics::initial_jmap_sync_mailbox_es(mailbox_count));

    let mut ordered: Vec<_> = map.path_by_id.iter().collect();
    ordered.sort_by(|(left_id, left), (right_id, right)| {
        let inbox = |id: &str| map.inbox_id.as_deref() == Some(id);
        inbox(right_id)
            .cmp(&inbox(left_id))
            .then_with(|| left.cmp(right))
    });

    for (mailbox_id, path) in ordered {
        let mut position = 0;
        loop {
            let page = client.query_mailbox(mailbox_id, position, account.sync_after)?;
            if page.is_empty() {
                break;
            }
            position += page.len();
            let unknown: Vec<String> = page
                .into_iter()
                .filter_map(|id| match store.jmap_known_uid(&account.name, &id) {
                    Ok(None) => Some(Ok(id)),
                    Ok(Some(_)) => None,
                    Err(error) => Some(Err(error)),
                })
                .collect::<Result<_, _>>()?;
            for chunk in unknown.chunks(jmap_client::GET_CHUNK) {
                let batch = client.get_email_meta(chunk)?;
                crate::debug_log!("{}", crate::labels::diagnostics::downloading_message_s_done(path, batch.len(), summary.new_messages));
                summary.new_messages +=
                    ingest_batch(store, account, client, map, &batch, Some(path))?;
                on_progress(*summary)?;
            }
            // Servers may cap the page size below the requested limit, so
            // only an empty page proves the mailbox is exhausted.
        }
        summary.folders_done += 1;
        on_progress(*summary)?;
    }

    Ok(())
}

/// Applies one account-wide change set: deletions, flag/mailbox updates, and
/// newly created messages.
fn sync_delta(
    store: &mut EmailStore,
    account: &Account,
    client: &JmapClient,
    map: &MailboxMap,
    changes: jmap_client::EmailChanges,
    summary: &mut SyncSummary,
    on_progress: &mut impl FnMut(SyncSummary) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    summary.removed_messages +=
        store.delete_jmap_messages(&account.name, JMAP_UIDVALIDITY, &changes.destroyed)? as usize;

    let mut touched: Vec<String> = changes
        .created
        .iter()
        .chain(&changes.updated)
        .filter(|id| !changes.destroyed.contains(id))
        .cloned()
        .collect();
    touched.sort();
    touched.dedup();

    for chunk in touched.chunks(jmap_client::GET_CHUNK) {
        let batch = client.get_email_meta(chunk)?;
        let mut fresh = Vec::new();
        for meta in &batch {
            let Some(folder) = map.primary_folder(meta) else {
                // Every placement is ignored; drop our copy if we have one.
                // Not while a move the reader made still speaks for it: the
                // row carries that move, and dropping it would leave the
                // email where the server has it, to come back as new mail.
                if store.jmap_move_held(&account.name, JMAP_UIDVALIDITY, &meta.id)? {
                    continue;
                }
                store.delete_jmap_messages(
                    &account.name,
                    JMAP_UIDVALIDITY,
                    std::slice::from_ref(&meta.id),
                )?;
                continue;
            };
            match store.jmap_known_uid(&account.name, &meta.id)? {
                Some(uid)
                    if store.apply_jmap_message_state(
                        &account.name,
                        JMAP_UIDVALIDITY,
                        uid,
                        folder,
                        meta.flags,
                    )? =>
                {
                    summary.refreshed_flags += 1;
                }
                _ if account.sync_after.is_some() && meta.received_at.is_none() => {
                    return Err("The JMAP server omitted the delivery date. Try syncing again.".into());
                }
                _ if meta.received_at < account.sync_after => continue,
                _ => fresh.push(meta.clone()),
            }
        }
        summary.new_messages += ingest_batch(store, account, client, map, &fresh, None)?;
        on_progress(*summary)?;
    }

    Ok(())
}

/// Downloads raw bodies and commits one batch. `folder_hint` places messages
/// whose mailboxes are all ignored during the initial per-mailbox walk.
fn ingest_batch(
    store: &mut EmailStore,
    account: &Account,
    client: &JmapClient,
    map: &MailboxMap,
    batch: &[EmailMeta],
    folder_hint: Option<&str>,
) -> Result<usize, Box<dyn Error>> {
    let mut messages = Vec::with_capacity(batch.len());
    for meta in batch {
        let Some(folder) = map.primary_folder(meta).or(folder_hint) else {
            continue;
        };
        let uid = store.jmap_uid(&account.name, &meta.id)?;
        let raw = client.download_blob(&meta.blob_id)?;
        messages.push(NewMessage::from_raw_email(
            &account.name,
            folder,
            JMAP_UIDVALIDITY,
            uid,
            meta.flags,
            meta.size_bytes,
            &raw,
        )?);
    }
    store.upsert_messages(&messages)?;
    Ok(messages.len())
}

/// Immediately sends everything the account owes the server, in order,
/// through `Email/set`. Mirrors [`sync::push_events`] for the IMAP path:
/// an event stays the local truth afterwards, and only a change set showing
/// the server carrying it retires it.
pub fn push_events(
    store: &mut EmailStore,
    account: &Account,
    client: &JmapClient,
) -> Result<(), Box<dyn Error>> {
    let mut mailboxes: Option<Vec<jmap_client::JmapMailbox>> = None;
    sync::push_owed_events(store, account, &mut |store, push| {
        let (Push::Flags { uidvalidity, .. } | Push::Move { uidvalidity, .. } | Push::Delete { uidvalidity, .. }) = push;
        // An event recorded under another UIDVALIDITY is not this
        // protocol's to send, and stays owed.
        if *uidvalidity != JMAP_UIDVALIDITY {
            return Ok(false);
        }
        match push {
            Push::Flags { flags, .. } => {
                let mut updates = Vec::with_capacity(flags.len());
                for change in flags {
                    // No alias means the email vanished; there is nothing
                    // left to send the change to, so it stops owing a push.
                    if let Some(email_id) = store.jmap_email_id(&account.name, change.uid)? {
                        updates.push((email_id, change.read, change.flagged, change.color));
                    }
                }
                client.set_keywords(&updates)?;
            }
            Push::Move { uids, target, .. } => {
                let mailboxes = match &mailboxes {
                    Some(mailboxes) => mailboxes,
                    None => mailboxes.insert(client.list_mailboxes()?),
                };
                // The target mailbox vanished upstream: the move is
                // permanently obsolete, and settled as such.
                let Some(mailbox_id) =
                    mailboxes.iter().find(|mailbox| mailbox.path == *target).map(|mailbox| mailbox.id.clone())
                else {
                    return Ok(true);
                };
                let mut updates = Vec::with_capacity(uids.len());
                for uid in uids {
                    if let Some(email_id) = store.jmap_email_id(&account.name, *uid)? {
                        updates.push((email_id, mailbox_id.clone()));
                    }
                }
                client.set_mailboxes(&updates)?;
            }
            Push::Delete { uids, .. } => {
                let mut email_ids = Vec::with_capacity(uids.len());
                for uid in uids {
                    if let Some(email_id) = store.jmap_email_id(&account.name, *uid)? {
                        email_ids.push(email_id);
                    }
                }
                client.destroy_emails(&email_ids)?;
            }
        }
        Ok(true)
    })
}
