//! Synchronization of one configured IMAP account into the local store.

pub mod imap;
pub mod jmap;
pub mod mcp_send;
pub mod outbox;
pub mod pop3;

use std::error::Error;
use std::time::{Duration, Instant};

use crate::content::email::{Account, FolderRole, SpecialUse};
use crate::protocol::imap_client::{self, ImapSession};
use crate::sync::imap::SyncState;
use crate::store::{fold_flags, AccountEventKind, EmailStore, EventKind, NewMessage, OwedAccountEvent, OwedEvent, OwedFlags};

pub use crate::sync::imap::SyncScope;

pub use crate::protocol::net::{offline, set_offline};
pub use crate::protocol::progress::{SyncStage, SyncSummary};

/// Bounds how often a worker's progress reaches the event loop. A bulk
/// download commits hundreds of batches a second; one event per batch would
/// put input behind a queue of them and cost frames. Progress is coalesced
/// to the newest report per interval instead, and callers send the final
/// summary unconditionally so the throttle can never swallow the end of a
/// pass.
pub struct ProgressThrottle {
    interval: Duration,
    last: Option<Instant>,
}

impl ProgressThrottle {
    pub fn new(interval: Duration) -> Self {
        ProgressThrottle { interval, last: None }
    }

    /// The default spacing between progress events: ten a second.
    pub fn per_frame_budget() -> Self {
        ProgressThrottle::new(Duration::from_millis(100))
    }

    /// Whether a report timed `now` may be sent, marking it as sent when so.
    pub fn admit(&mut self, now: Instant) -> bool {
        let due = self
            .last
            .is_none_or(|last| now.duration_since(last) >= self.interval);
        if due {
            self.last = Some(now);
        }
        due
    }
}

/// An account's folders sorted by what the configuration says of each.
///
/// Ignored folders skip message sync but are still recorded, so they remain
/// visible as move/archive/trash targets. Hidden folders are synchronized
/// like listed ones; they only drop out of the folder list.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct FolderPlan {
    /// Listed and hidden together, in the order the server named them: the
    /// folders a pass reads messages from.
    pub synced: Vec<String>,
    pub listed: Vec<String>,
    pub hidden: Vec<String>,
    pub ignored: Vec<String>,
}

impl FolderPlan {
    pub(crate) fn of(account: &Account, paths: impl IntoIterator<Item = String>) -> Self {
        let mut plan = FolderPlan::default();
        for path in paths {
            match account.folder_role(&path) {
                FolderRole::Ignored => plan.ignored.push(path),
                FolderRole::Hidden => {
                    plan.hidden.push(path.clone());
                    plan.synced.push(path);
                }
                FolderRole::Listed => {
                    plan.listed.push(path.clone());
                    plan.synced.push(path);
                }
            }
        }
        plan
    }
}

/// Records the account's folders, then drops the rows filed under folders
/// message sync no longer covers, and says how many went.
///
/// Those rows — under a folder now ignored, or deleted on the server — would
/// otherwise linger as unreconciled ghosts. Ignored folders stay browsable as
/// move targets; only their stale synced rows go (local-move placeholders
/// are kept).
pub(crate) fn register_folders(
    store: &mut EmailStore,
    account: &Account,
    plan: &FolderPlan,
    roles: &[(String, SpecialUse)],
) -> Result<usize, Box<dyn Error>> {
    store.replace_imap_folders_with_roles(
        &account.name,
        &plan.listed,
        &plan.hidden,
        &plan.ignored,
        roles,
    )?;
    Ok(store.remove_messages_outside_folders(&account.name, &plan.synced)? as usize)
}

/// What every pass ends with, whatever protocol ran it: new mail joins the
/// conversations already stored, addresses nothing points at any more are
/// reaped where the pass is one that removes rows, settled events past
/// their horizon are swept, and the caller hears the final count.
pub(crate) fn finish_pass(
    store: &mut EmailStore,
    summary: &mut SyncSummary,
    reap: bool,
    on_progress: &mut impl FnMut(SyncSummary) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    store.rebuild_threads()?;
    if reap {
        summary.reaped_addresses = store.reap_addresses()?;
    }
    // Events the server has long been seen to carry, or never will be.
    store.sweep_settled_events()?;
    on_progress(*summary)
}

/// One round the protocol sends: a run of consecutive owed events of one
/// kind, in one folder and UIDVALIDITY (and, for a move, to one target).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Push {
    Flags { folder: String, uidvalidity: u32, flags: Vec<OwedFlags> },
    Move { folder: String, uidvalidity: u32, uids: Vec<u32>, target: String },
    Delete { folder: String, uidvalidity: u32, uids: Vec<u32> },
}

/// Sends every event an account owes its server through `send`, in the
/// order the store hands them out: flags, then moves, then deletes, each
/// oldest first, batched where consecutive events go the same way.
///
/// `send` is the protocol's half: it is handed one [`Push`] and answers
/// whether it is settled — sent, or addressed to something that no longer
/// exists. A settled batch is confirmed by revision, so a mark made while
/// `send` was in flight still owes a push and is sent by the next one. An
/// unsettled batch is left owed.
pub(crate) fn push_owed_events(
    store: &mut EmailStore,
    account: &Account,
    send: &mut impl FnMut(&mut EmailStore, &Push) -> Result<bool, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let owed = store.owed_events(&account.name)?;
    let same_round = |a: &OwedEvent, b: &OwedEvent| {
        a.kind.is_flag() == b.kind.is_flag()
            && (a.kind.is_flag() || a.kind == b.kind)
            && a.folder == b.folder
            && a.uidvalidity == b.uidvalidity
            && a.target == b.target
    };
    let mut start = 0;
    while start < owed.len() {
        let first = &owed[start];
        let mut end = start + 1;
        while end < owed.len() && same_round(first, &owed[end]) {
            end += 1;
        }
        let batch = &owed[start..end];
        let uids = || batch.iter().map(|event| event.uid).collect::<Vec<_>>();
        let push = match first.kind {
            EventKind::Read | EventKind::Flagged | EventKind::FlagColor => Push::Flags {
                folder: first.folder.clone(),
                uidvalidity: first.uidvalidity,
                flags: fold_flags(batch),
            },
            EventKind::Move => Push::Move {
                folder: first.folder.clone(),
                uidvalidity: first.uidvalidity,
                uids: uids(),
                target: first.target.clone().unwrap_or_default(),
            },
            EventKind::Delete => Push::Delete {
                folder: first.folder.clone(),
                uidvalidity: first.uidvalidity,
                uids: uids(),
            },
        };
        if send(store, &push)? {
            store.confirm_events(batch)?;
        }
        start = end;
    }
    Ok(())
}

/// Sends every account event an account owes its server through `send`,
/// oldest first, folder commands before appends. `send` answers whether the
/// event is settled on the server: a sent folder command is confirmed and
/// waits for a listing to carry it; an append the server took is retired
/// at once, since the APPEND's answer is the observation.
pub(crate) fn push_owed_account_events(
    store: &mut EmailStore,
    account: &Account,
    send: &mut impl FnMut(&mut EmailStore, &OwedAccountEvent) -> Result<bool, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    for event in store.owed_account_events(&account.name)? {
        if !send(store, &event)? {
            continue;
        }
        match event.kind {
            AccountEventKind::Append => store.retire_account_events(std::slice::from_ref(&event))?,
            _ => store.confirm_account_events(std::slice::from_ref(&event))?,
        }
    }
    Ok(())
}

/// Reads an account whole: the latest pass, then backfill passes until one
/// finds nothing more below the stored window.
///
/// The window runs the two on separate threads and never waits for the
/// second. A command-line run has nobody to keep responsive and is asked for
/// the whole account, so it runs them one after the other on one session.
pub fn sync_all_folders(
    store: &mut EmailStore,
    account: &Account,
    session: &mut ImapSession,
) -> Result<SyncSummary, Box<dyn Error>> {
    let mut summary =
        sync_all_folders_with_progress(store, account, session, SyncScope::Latest, |_| Ok(()))?;
    loop {
        let pass = sync_all_folders_with_progress(
            store,
            account,
            session,
            SyncScope::Backfill,
            |_| Ok(()),
        )?;
        summary.new_messages += pass.new_messages;
        summary.full |= pass.full;
        if pass.new_messages == 0 {
            return Ok(summary);
        }
    }
}

/// Synchronizes every folder and reports cumulative progress immediately after
/// each folder is committed, allowing a GUI to refresh without waiting for a
/// large account-wide pass to finish.
pub fn sync_all_folders_with_progress(
    store: &mut EmailStore,
    account: &Account,
    session: &mut ImapSession,
    scope: SyncScope,
    mut on_progress: impl FnMut(SyncSummary) -> Result<(), Box<dyn Error>>,
) -> Result<SyncSummary, Box<dyn Error>> {
    let latest = scope == SyncScope::Latest;
    if latest {
        // Everything the reader did reaches the server before any folder is
        // read, in the order it was done: flags first, so a mark lands on
        // the message before the move that takes it out of the folder; then
        // moves and deletes, so the pass never reads the server's copy under
        // a folder the reader watched it leave.
        push_events(store, account, session)?;
    }

    let supports_condstore = latest && session.capabilities()?.has_str("CONDSTORE");
    let discovered = imap_client::list_folders(session)?;
    if discovered.is_empty() {
        return Err("IMAP server reported no selectable folders".into());
    }
    // The SPECIAL-USE roles the server declared, kept beside the plan so
    // the store learns which folder is the trash, the drafts or Gmail's All
    // Mail without reading their names.
    let roles: Vec<_> = discovered
        .iter()
        .filter_map(|entry| Some((entry.path.clone(), entry.special_use?)))
        .collect();
    // A folder the reader created, renamed or deleted is in the store
    // already; a listing fetched before the server heard of it is read as
    // though it had.
    let listed = store.resolve_folder_listing(&account.name, discovered.into_iter().map(|entry| entry.path).collect())?;
    let plan = FolderPlan::of(account, listed);
    let folders = &plan.synced;

    // Folder discovery is its own committed phase. Notify the GUI before any
    // message bodies are requested, including folders that currently contain
    // no locally synchronized messages.
    //
    // The folder list, and the rows filed under folders that have left it,
    // belong to the latest pass alone: two passes rewriting the same table
    // from two connections would take turns undoing each other, and the
    // backfill's list is always the staler of the two.
    let mut purged = 0;
    if latest {
        purged = register_folders(store, account, &plan, &roles)?;
        if purged > 0 {
            crate::debug_log!("{}", crate::labels::diagnostics::purged_stored_message_s_from_ignored_2(purged));
        }
    }
    let mut summary = SyncSummary {
        folders: folders.len(),
        removed_messages: purged,
        ..SyncSummary::default()
    };
    on_progress(summary)?;
    if folders.is_empty() {
        return Err("all selectable IMAP folders are ignored".into());
    }

    match scope {
        SyncScope::Latest => crate::debug_log!("{}", crate::labels::diagnostics::syncing_folder_s(folders.len())),
        SyncScope::Backfill => {
            crate::debug_log!("{}", crate::labels::diagnostics::backfilling_folder_s(folders.len()))
        }
    }
    for folder in folders {
        let completed = summary;
        let folder_summary = sync_folder(store, account, session, folder, supports_condstore, scope, |progress| {
            let mut cumulative = completed;
            cumulative.new_messages += progress.new_messages;
            cumulative.refreshed_flags += progress.refreshed_flags;
            cumulative.full |= progress.full;
            on_progress(cumulative)
        })?;
        summary.new_messages += folder_summary.new_messages;
        summary.refreshed_flags += folder_summary.refreshed_flags;
        summary.removed_messages += folder_summary.removed_messages;
        summary.full |= folder_summary.full;
        summary.folders_done += 1;
        on_progress(summary)?;
    }

    // Backfilled mail joins the conversations already on screen, so the
    // threads are rebuilt for either pass. Reaping addresses is a cleanup of
    // what nothing points at any more, and belongs to the pass that also
    // removes rows.
    finish_pass(store, &mut summary, latest, &mut on_progress)?;

    // IDLE observes only the currently selected mailbox. Return to INBOX so
    // continuous sync wakes promptly for normal mail delivery; timeout passes
    // still synchronize every folder. The backfill connection never idles.
    if latest && let Some(inbox) = folders.iter().find(|folder| folder.eq_ignore_ascii_case("INBOX")) {
        session.select("INBOX")?;
        // A message moved out of INBOX after its turn in this pass is gone
        // before IDLE starts, and IDLE never mentions it.
        summary.inbox_changed = supports_condstore && changed_since_read(store, account, session, inbox)?;
    }
    store_pushed_flags(store, account, session)?;

    Ok(summary)
}

/// Whether a folder's HIGHESTMODSEQ moved past the snapshot the pass stored
/// for it. A server that reports none gives nothing to compare.
fn changed_since_read(
    store: &EmailStore,
    account: &Account,
    session: &mut ImapSession,
    folder: &str,
) -> Result<bool, Box<dyn Error>> {
    let Some(status) = imap_client::folder_status(session, folder)? else {
        return Ok(false);
    };
    let (Some(uidvalidity), Some(now)) = (status.uidvalidity, status.highest_modseq) else {
        return Ok(false);
    };
    Ok(snapshot_is_stale(store.highest_modseq(&account.name, folder, uidvalidity)?, now))
}

/// A snapshot missing under the folder's current UIDVALIDITY is stale too:
/// the folder was recreated after the pass read it.
fn snapshot_is_stale(read: Option<u64>, now: u64) -> bool {
    read != Some(now)
}

/// Writes the flag changes the server pushed while other commands ran, in
/// the order they arrived.
fn store_pushed_flags(
    store: &mut EmailStore,
    account: &Account,
    session: &mut ImapSession,
) -> Result<(), Box<dyn Error>> {
    let pushed = session.take_pushed_flags();
    for run in pushed.chunk_by(|a, b| a.folder == b.folder && a.uidvalidity == b.uidvalidity) {
        let updates: Vec<_> = run.iter().map(|push| (push.uid, push.flags)).collect();
        store.update_flags(&account.name, &run[0].folder, run[0].uidvalidity, &updates)?;
    }
    Ok(())
}

/// Case-insensitive whole-path glob matching for ignored mail folders.
/// `*` matches any sequence (including `/`) and `?` matches one character.
pub(crate) fn folder_matches_glob(pattern: &str, folder: &str) -> bool {
    let mut expression = String::from("(?i)^");
    for character in pattern.chars() {
        match character {
            '*' => expression.push_str(".*"),
            '?' => expression.push('.'),
            literal => expression.push_str(&regex::escape(&literal.to_string())),
        }
    }
    expression.push('$');
    regex::Regex::new(&expression)
        .expect("escaped folder glob is always a valid regex")
        .is_match(folder)
}

/// Immediately sends everything an account owes the server, in order. This
/// is the mark worker's push as well as the start of every pass: an IMAP
/// IDLE connection wakes for server changes, not local UI actions, so
/// waiting for the regular synchronization pass would otherwise delay
/// propagation until its timeout.
///
/// An event stays the local truth after this returns. It is retired only
/// once a snapshot shows the server carrying it, which is what keeps a
/// snapshot fetched before this push reached the server from undoing the
/// user's mark.
pub fn push_events(
    store: &mut EmailStore,
    account: &Account,
    session: &mut ImapSession,
) -> Result<(), Box<dyn Error>> {
    // Folder commands first: a mark or a move under a renamed or created
    // folder names the mailbox the rename or create makes.
    push_owed_account_events(store, account, &mut |store, event| {
        let told = match event.kind {
            AccountEventKind::FolderCreate => imap_client::create_folder(session, &event.path),
            AccountEventKind::FolderDelete => imap_client::delete_folder(session, &event.path),
            AccountEventKind::FolderRename => {
                imap_client::rename_folder(session, &event.path, event.target.as_deref().unwrap_or_default())
            }
            AccountEventKind::Append => match event.payload.as_deref() {
                Some(raw) => imap_client::append_sent(session, &event.path, raw),
                None => Ok(()),
            },
        };
        match told {
            Ok(()) => Ok(true),
            // The server answered and said no: a name it will not take, a
            // folder it does not have. Telling it again would not change
            // the answer, so the event goes and the next listing is
            // believed instead. The connection is fine.
            Err(error) if imap_client::is_refusal(&*error) => {
                crate::debug_log!("{}", crate::labels::diagnostics::folder_command_failed(imap_client::describe_error(&*error)));
                store.retire_account_events(std::slice::from_ref(event))?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    })?;
    push_owed_events(store, account, &mut |_, push| {
        // A false result from the client means UIDVALIDITY changed and
        // these UIDs are permanently obsolete; either way this exact state
        // is done with.
        match push {
            Push::Flags { folder, uidvalidity, flags } => {
                let updates = flags
                    .iter()
                    .map(|change| imap_client::FlagUpdate {
                        uid: change.uid,
                        read: change.read,
                        flagged: change.flagged,
                        color: change.color,
                    })
                    .collect::<Vec<_>>();
                imap_client::set_message_flags(session, folder, *uidvalidity, &updates)?;
            }
            Push::Move { folder, uidvalidity, uids, target } => {
                imap_client::move_messages(session, folder, *uidvalidity, uids, target)?;
            }
            Push::Delete { folder, uidvalidity, uids } => {
                imap_client::delete_messages(session, folder, *uidvalidity, uids)?;
            }
        }
        Ok(true)
    })
}

fn sync_folder(
    store: &mut EmailStore,
    account: &Account,
    session: &mut ImapSession,
    folder: &str,
    supports_condstore: bool,
    scope: SyncScope,
    on_progress: impl FnMut(SyncSummary) -> Result<(), Box<dyn Error>>,
) -> Result<SyncSummary, Box<dyn Error>> {
    match scope {
        SyncScope::Latest => {
            sync_folder_latest(store, account, session, folder, supports_condstore, on_progress)
        }
        SyncScope::Backfill => backfill_folder(store, account, session, folder, on_progress),
    }
}

/// Turns a downloaded batch into stored rows, and says how many landed.
fn commit_batch(
    store: &mut EmailStore,
    account: &Account,
    folder: &str,
    uidvalidity: u32,
    batch: &[imap_client::FetchedMessage],
) -> Result<usize, Box<dyn Error>> {
    let messages = batch
        .iter()
        .map(|message| {
            NewMessage::from_raw_email(
                &account.name,
                folder,
                uidvalidity,
                message.uid,
                message.flags,
                message.size_bytes,
                &message.raw,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    store.upsert_messages(&messages)?;
    Ok(messages.len())
}

/// Walks one folder down through the mail below the store's window.
///
/// This is the half of a folder nobody is waiting for, so it does none of
/// the work the latest pass does on the reader's behalf: no mark is pushed,
/// no flag is refreshed, and no row is removed. A folder the latest pass has
/// not reached yet has no window to walk down from and is left for the next
/// time round.
fn backfill_folder(
    store: &mut EmailStore,
    account: &Account,
    session: &mut ImapSession,
    folder: &str,
    mut on_progress: impl FnMut(SyncSummary) -> Result<(), Box<dyn Error>>,
) -> Result<SyncSummary, Box<dyn Error>> {
    let known = store.sync_state(&account.name, folder)?.map(SyncState::from);
    if known.is_none() {
        return Ok(SyncSummary { folders: 1, ..SyncSummary::default() });
    }

    let mut downloaded = 0;
    crate::sync::imap::fetch_new_on_session_with_progress_condstore(
        session,
        folder,
        known,
        false,
        None,
        SyncScope::Backfill,
        account.sync_after,
        &mut |uidvalidity, batch| {
            downloaded += commit_batch(store, account, folder, uidvalidity, batch)?;
            on_progress(SyncSummary {
                folders: 1,
                new_messages: downloaded,
                ..SyncSummary::default()
            })
        },
    )?;

    Ok(SyncSummary { folders: 1, new_messages: downloaded, ..SyncSummary::default() })
}

/// Reads one folder's newest mail and refreshes the flags of what is stored.
fn sync_folder_latest(
    store: &mut EmailStore,
    account: &Account,
    session: &mut ImapSession,
    folder: &str,
    supports_condstore: bool,
    mut on_progress: impl FnMut(SyncSummary) -> Result<(), Box<dyn Error>>,
) -> Result<SyncSummary, Box<dyn Error>> {
    let known = store.sync_state(&account.name, folder)?.map(SyncState::from);
    let changed_since = if supports_condstore {
        match known {
            Some(state) => store.highest_modseq(&account.name, folder, state.uidvalidity)?,
            None => None,
        }
    } else {
        None
    };

    // One STATUS round trip decides whether the folder changed at all since
    // the stored CONDSTORE snapshot. This is what keeps a whole-account pass
    // fast enough to run on every IDLE wake-up: unchanged folders cost one
    // command instead of a SELECT, two UID SEARCHes and a flags FETCH each.
    if let (Some(state), Some(stored_modseq)) = (known, changed_since)
        && let Some(status) = imap_client::folder_status(session, folder)? {
            // The message-count comparison catches expunges that did not move
            // HIGHESTMODSEQ, and folders still holding rows the server no
            // longer has (leftovers from before expunge reconciliation).
            if status.uidvalidity == Some(state.uidvalidity)
                && status.highest_modseq == Some(stored_modseq)
                && status.messages
                    == Some(store.count_synced_messages(&account.name, folder)? as u32)
            {
                return Ok(SyncSummary {
                    folders: 1,
                    ..SyncSummary::default()
                });
            }
        }
    let mut downloaded = 0;
    let fetch = crate::sync::imap::fetch_new_on_session_with_progress_condstore(
        session,
        folder,
        known,
        supports_condstore,
        changed_since,
        SyncScope::Latest,
        account.sync_after,
        &mut |uidvalidity, batch| {
            downloaded += commit_batch(store, account, folder, uidvalidity, batch)?;
            on_progress(SyncSummary {
                folders: 1,
                new_messages: downloaded,
                ..SyncSummary::default()
            })
        },
    )?;

    // Pushed changes read before the flags FETCH are older than its answer.
    store_pushed_flags(store, account, session)?;
    store.update_flags(&account.name, folder, fetch.uidvalidity, &fetch.flag_updates)?;

    // Applying the snapshot may have found it contradicting a mark the server
    // had already been sent — a snapshot fetched before the push landed, or a
    // server that dropped the change. The message keeps the state the user
    // gave it locally, so send that state again rather than leave the two
    // disagreeing until the next pass.
    if store.owes_push(&account.name)? || store.owes_account_push(&account.name)? {
        push_events(store, account, session)?;
    }

    // Everything the server holds is now stored, so a row surplus can only be
    // messages expunged upstream (deleted or moved away by another client or
    // a server-side rule) — or leftovers of a voided UIDVALIDITY. One UID
    // inventory reconciles them; folders without a surplus skip it.
    // The inventory covers the window the store claims to hold, not the
    // whole mailbox: while the backfill pass is still walking down, the
    // store is short of EXISTS on every pass, and a `UID SEARCH ALL` over
    // two hundred thousand messages on every IDLE wake-up would be a price
    // paid to ask about mail this pass never touched. Every stored row of
    // this UIDVALIDITY sits inside the window by construction, so a row the
    // server has expunged is still found. Rows left over from a voided
    // UIDVALIDITY go whatever the window says.
    let mut removed = 0;
    if store.count_synced_messages(&account.name, folder)? != u64::from(fetch.exists) {
        let covered = store
            .sync_state(&account.name, folder)?
            .filter(|state| state.uidvalidity == fetch.uidvalidity);
        let (window, live) = match covered {
            Some(state) => (
                (state.min_uid, state.max_uid),
                imap_client::live_uids_in(session, state.min_uid, state.max_uid)?,
            ),
            // Nothing of this UIDVALIDITY is stored, so the whole range is
            // free to sweep: what it finds are the void rows alone.
            None => ((0, u32::MAX), Vec::new()),
        };
        removed = store
            .remove_absent_messages(&account.name, folder, fetch.uidvalidity, window, &live)?
            as usize;
        if removed > 0 {
            crate::debug_log!("{}", crate::labels::diagnostics::removed_message_s_expunged_server(folder, removed));
        }
    }

    if let Some(highest_modseq) = fetch.highest_modseq {
        store.set_highest_modseq(&account.name, folder, fetch.uidvalidity, highest_modseq)?;
    }

    Ok(SyncSummary {
        folders: 1,
        new_messages: downloaded,
        refreshed_flags: fetch.flag_updates.len(),
        removed_messages: removed,
        reaped_addresses: 0,
        full: fetch.full,
        // The caller counts folders off; one folder's own summary says
        // nothing about the pass around it.
        folders_done: 0,
        inbox_changed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::{snapshot_is_stale, ProgressThrottle};
    use std::time::{Duration, Instant};

    #[test]
    fn a_folder_whose_modseq_moved_after_the_read_is_stale() {
        assert!(snapshot_is_stale(Some(928345), 928349));
    }

    #[test]
    fn a_folder_still_at_the_read_modseq_is_current() {
        assert!(!snapshot_is_stale(Some(928349), 928349));
    }

    #[test]
    fn a_folder_with_no_snapshot_under_its_uidvalidity_is_stale() {
        assert!(snapshot_is_stale(None, 928349));
    }

    #[test]
    fn a_progress_throttle_admits_the_first_report_and_then_spaces_them() {
        let interval = Duration::from_millis(100);
        let mut throttle = ProgressThrottle::new(interval);
        let start = Instant::now();
        assert!(throttle.admit(start), "the first report has nothing to wait behind");
        assert!(!throttle.admit(start + interval / 2));
        assert!(throttle.admit(start + interval));
    }

    #[test]
    fn a_throttle_spaces_a_flood_of_reports_by_its_interval() {
        let interval = Duration::from_millis(100);
        let mut throttle = ProgressThrottle::new(interval);
        let start = Instant::now();
        // One report a millisecond over a second, as a bulk download commits.
        let admitted = (0..1000)
            .filter(|step| throttle.admit(start + Duration::from_millis(*step)))
            .count();
        assert_eq!(admitted, 10);
    }

    use super::folder_matches_glob;

    #[test]
    fn ignored_folder_globs_match_whole_paths_case_insensitively() {
        assert!(folder_matches_glob("Spam", "SPAM"));
        assert!(folder_matches_glob("Archive/*", "Archive/2025"));
        assert!(folder_matches_glob("Lists/?ust", "lists/Rust"));
        assert!(folder_matches_glob("Old*", "Old/Deep/Folder"));
        assert!(!folder_matches_glob("Spam", "Spam/Maybe"));
        assert!(!folder_matches_glob("Archive/*", "Archive"));
        assert!(!folder_matches_glob("Lists/?ust", "Lists/Trust"));
    }

    #[test]
    fn glob_metacharacters_other_than_star_and_question_are_literal() {
        assert!(folder_matches_glob("Receipts [old]", "Receipts [old]"));
        assert!(!folder_matches_glob("Receipts [old]", "Receipts o"));
    }

    use super::{finish_pass, push_owed_events, register_folders, FolderPlan, Push, SyncSummary};
    use crate::content::email::{Account, MessageFlags};
    use crate::store::{EmailStore, NewMessage};

    fn temp_store(name: &str) -> EmailStore {
        let path = std::env::temp_dir().join(format!(
            "inboxctl-sync-{}-{}.db",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_file(&path);
        EmailStore::open(&path).expect("open temp store")
    }

    fn account() -> Account {
        toml::from_str(
            "name = \"Mail\"\nemail_address = \"jane@example.com\"\n\
             ignored_folders = [\"Spam\"]\n\
             [ui]\nhidden_folders = [\"Lists/*\"]\n\
             [incoming]\nprotocol = \"imap\"\nhost = \"imap.example.com\"\nport = 993\n\
             security = \"tls\"\nusername = \"jane\"\nauth = \"password\"\n\
             [outgoing]\nprotocol = \"smtp\"\nhost = \"smtp.example.com\"\nport = 587\n\
             security = \"start_tls\"\nusername = \"jane\"\nauth = \"password\"\n",
        )
        .expect("an account")
    }

    fn store_message(store: &mut EmailStore, folder: &str, uid: u32) {
        let raw = format!(
            "From: a@example.com\r\nSubject: {folder} {uid}\r\n\
             Message-ID: <{uid}@{folder}.example.com>\r\n\r\nbody\r\n"
        );
        let message = NewMessage::from_raw_email(
            "Mail",
            folder,
            1,
            uid,
            MessageFlags::default(),
            raw.len() as u64,
            raw.as_bytes(),
        )
        .expect("a message");
        store.upsert_messages(&[message]).expect("stored");
    }

    fn paths(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_plan_reads_hidden_folders_and_only_records_ignored_ones() {
        let plan = FolderPlan::of(&account(), paths(&["INBOX", "Spam", "Lists/Rust", "Work"]));
        assert_eq!(plan.synced, paths(&["INBOX", "Lists/Rust", "Work"]));
        assert_eq!(plan.listed, paths(&["INBOX", "Work"]));
        assert_eq!(plan.hidden, paths(&["Lists/Rust"]));
        assert_eq!(plan.ignored, paths(&["Spam"]));
    }

    #[test]
    fn registering_folders_drops_the_rows_of_folders_no_longer_read() {
        let mut store = temp_store("register");
        store_message(&mut store, "INBOX", 1);
        store_message(&mut store, "Spam", 2);
        store_message(&mut store, "Gone", 3);

        let plan = FolderPlan::of(&account(), paths(&["INBOX", "Spam"]));
        let purged = register_folders(&mut store, &account(), &plan, &[]).expect("registered");

        assert_eq!(purged, 2, "one row under an ignored folder, one under a deleted one");
        assert_eq!(store.count_synced_messages("Mail", "INBOX").expect("counted"), 1);
        assert_eq!(store.count_synced_messages("Mail", "Spam").expect("counted"), 0);
    }

    #[test]
    fn a_pass_always_ends_by_reporting_the_summary_it_finished_with() {
        let mut store = temp_store("finish");
        let mut summary = SyncSummary { folders: 2, folders_done: 2, ..SyncSummary::default() };
        let mut reports = Vec::new();
        finish_pass(&mut store, &mut summary, true, &mut |report: SyncSummary| {
            reports.push(report.folders_done);
            Ok(())
        })
        .expect("finished");
        assert_eq!(reports, [2]);

        // A listener that gives up stops the pass, as it does mid-download.
        let stopped = finish_pass(&mut store, &mut summary, false, &mut |_| Err("closed".into()));
        assert!(stopped.is_err());
    }

    #[test]
    fn account_events_are_pushed_folders_first_and_only_an_append_is_settled_by_its_answer() {
        use super::push_owed_account_events;
        use crate::store::AccountEventKind;
        let mut store = temp_store("account-events");
        let account = account();
        store.queue_append("Mail", "Sent", b"letter").unwrap();
        store.add_imap_folder("Mail", "Work").unwrap();

        let mut sent = Vec::new();
        push_owed_account_events(&mut store, &account, &mut |_, event| {
            sent.push(event.kind);
            Ok(true)
        })
        .unwrap();
        assert_eq!(sent, [AccountEventKind::FolderCreate, AccountEventKind::Append]);
        // The append is settled by the server's answer; the folder command
        // waits for a listing to carry it, so it is confirmed but kept.
        let left = store.account_events_of("Mail").unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].kind, AccountEventKind::FolderCreate);
        assert!(!store.owes_account_push("Mail").unwrap());

        // A send that could not settle leaves the event owed.
        store.queue_append("Mail", "Sent", b"another").unwrap();
        push_owed_account_events(&mut store, &account, &mut |_, _| Ok(false)).unwrap();
        assert!(store.owes_account_push("Mail").unwrap());
        // A failed send stops the run and leaves it owed too.
        let failed = push_owed_account_events(&mut store, &account, &mut |_, _| Err("the line dropped".into()));
        assert!(failed.is_err());
        assert!(store.owes_account_push("Mail").unwrap());
    }

    #[test]
    fn a_settled_flag_change_stops_being_owed_and_an_unsettled_one_does_not() {
        let mut store = temp_store("drain");
        let account = account();
        store_message(&mut store, "INBOX", 1);
        store_message(&mut store, "Work", 2);
        let ids: Vec<i64> = ["INBOX", "Work"]
            .iter()
            .flat_map(|folder| store.list_account_folder("Mail", folder, 10).expect("listed"))
            .map(|row| row.id)
            .collect();
        store.set_message_flags(&ids, Some(true), None, None).expect("marked");

        let mut sent = Vec::new();
        push_owed_events(&mut store, &account, &mut |_, push| {
            let Push::Flags { folder, uidvalidity, flags } = push else { panic!("flags only") };
            sent.push((folder.clone(), *uidvalidity, flags.len()));
            Ok(folder == "INBOX")
        })
        .expect("drained");
        sent.sort();
        assert_eq!(sent, [("INBOX".to_string(), 1, 1), ("Work".to_string(), 1, 1)]);
        let owed = store.owed_events("Mail").expect("read");
        assert_eq!(owed.iter().map(|event| event.folder.as_str()).collect::<Vec<_>>(), ["Work"]);

        // A send that fails leaves the change owed and reaches the caller.
        let failed = push_owed_events(&mut store, &account, &mut |_, _| Err("the line dropped".into()));
        assert!(failed.is_err());
        assert!(store.owes_push("Mail").expect("read"));
    }

    /// `m r` then `m D`: the mark goes out before the move that takes the
    /// message out of the folder, whatever order they were queued in, and
    /// consecutive events going the same way share one round.
    #[test]
    fn events_are_pushed_flags_first_then_moves_then_deletes_in_batches() {
        let mut store = temp_store("push-order");
        let account = account();
        store_message(&mut store, "INBOX", 1);
        store_message(&mut store, "INBOX", 2);
        store_message(&mut store, "INBOX", 3);
        let ids: Vec<i64> =
            store.list_account_folder("Mail", "INBOX", 10).expect("listed").iter().map(|row| row.id).collect();
        store.move_messages(&ids[..1], "Mail", "Archive").expect("moved");
        store.set_message_flags(&ids, Some(true), None, None).expect("marked");
        store.move_messages(&ids[1..], "Mail", "Archive").expect("moved");

        let mut rounds = Vec::new();
        push_owed_events(&mut store, &account, &mut |_, push| {
            rounds.push(push.clone());
            Ok(true)
        })
        .expect("pushed");
        assert_eq!(rounds.len(), 2, "one flags round, one move round: {rounds:?}");
        assert!(matches!(&rounds[0], Push::Flags { flags, .. } if flags.len() == 3));
        assert!(matches!(&rounds[1], Push::Move { uids, target, .. } if uids.len() == 3 && target == "Archive"));
        assert!(!store.owes_push("Mail").expect("read"));
    }

    fn fetched(uid: u32, raw: &[u8]) -> crate::protocol::imap_client::FetchedMessage {
        crate::protocol::imap_client::FetchedMessage {
            uid,
            flags: MessageFlags::default(),
            size_bytes: raw.len() as u64,
            raw: raw.to_vec(),
        }
    }

    #[test]
    fn a_batch_stores_every_message_even_those_mailparse_refuses() {
        let mut store = temp_store("malformed");
        let batch = [
            fetched(3, b"From: a@example.com\r\nSubject: fine\r\n\r\nbody\r\n"),
            // Line endings converted twice: the line closing the headers is
            // `\r\r\n`, which mailparse refuses.
            fetched(2, b"From: b@example.com\r\r\nSubject: doubled\r\r\n\r\r\nbody\r\r\n"),
            // Nothing makes a header of a first line that opens with a space.
            fetched(1, b" folded with nothing above\r\n\r\nbody\r\n"),
        ];
        let stored = super::commit_batch(&mut store, &account(), "INBOX", 1, &batch).expect("committed");
        assert_eq!(stored, 3);
        assert_eq!(store.count_synced_messages("Mail", "INBOX").expect("counted"), 3);
    }

    #[test]
    fn a_message_with_doubled_line_endings_keeps_its_headers_and_its_raw_bytes() {
        let raw = b"From: Bea <b@example.com>\r\r\nSubject: doubled\r\r\n\r\r\nbody\r\r\n";
        let message =
            NewMessage::from_raw_email("Mail", "INBOX", 1, 2, MessageFlags::default(), raw.len() as u64, raw)
                .expect("a message");
        assert_eq!(message.subject, "doubled");
        assert_eq!(message.from_addr, "b@example.com");
        assert_eq!(message.body_text.trim_end(), "body");
        assert_eq!(message.body, raw);
    }
}
