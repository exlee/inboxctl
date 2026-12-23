//! What an IMAP pass asks a mailbox for: which half of a folder a pass is
//! responsible for, the window the store already holds, and how the mail
//! above and below that window is walked.
//!
//! The protocol client knows how to say things to a server. Which messages
//! are worth asking for, how many at a time, and in what order is sync
//! policy, and lives here beside the POP3 and JMAP sync modules.

use std::error::Error;

use crate::content::email::MessageFlags;
use crate::protocol::imap_client::{
    collect_messages, convert_flags, highest_modseq, select_condstore, uid_set, FetchedMessage,
    ImapSession, OnBatch,
};

/// How many messages one FETCH command covers during bulk sync.
const FETCH_CHUNK: u32 = 100;

/// Which half of a folder's mail a pass is responsible for.
///
/// Two passes run at once over two connections. `Latest` keeps up with the
/// server: mail newer than anything stored, and the flags of what is stored.
/// `Backfill` walks down through mail older than the stored window, which on
/// a large account runs for hours. Splitting them is what stops a message
/// arriving now, or a mark the reader just made, from waiting behind a
/// download of mail from years ago.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncScope {
    /// Above the stored window, plus the flags of everything in it.
    Latest,
    /// Below the stored window.
    Backfill,
}

/// How many of a folder's newest messages the first `Latest` pass takes when
/// the store holds nothing for it. Enough to fill the list the window opens
/// on; everything older is the backfill pass's to walk down through.
const LATEST_FIRST_WINDOW: u32 = 500;

/// How many messages one backfill pass takes from a folder before it lets
/// go of it. A fetch holds every message it downloaded until it returns, so
/// without this a folder of two hundred thousand would be walked down in one
/// call, holding all of it in memory and keeping the store under its writes
/// for hours. The next pass carries on where this one stopped: the window it
/// walks down from has moved with it.
const BACKFILL_STRIDE: usize = 500;

/// UID bounds of the store's copy of a folder.
#[derive(Debug, Clone, Copy)]
pub struct SyncState {
    pub uidvalidity: u32,
    pub min_uid: u32,
    pub max_uid: u32,
}

impl From<crate::store::StoredSyncState> for SyncState {
    fn from(state: crate::store::StoredSyncState) -> Self {
        SyncState {
            uidvalidity: state.uidvalidity,
            min_uid: state.min_uid,
            max_uid: state.max_uid,
        }
    }
}

/// One sync's worth of server data.
#[derive(Debug)]
pub struct SyncFetch {
    pub uidvalidity: u32,
    /// Newly downloaded messages (full content), newest first.
    pub messages: Vec<FetchedMessage>,
    /// Current flags of messages the store already holds, refreshed without
    /// re-downloading bodies. Empty on a full sync.
    pub flag_updates: Vec<(u32, MessageFlags)>,
    /// CONDSTORE snapshot covered by this fetch, when supported.
    pub highest_modseq: Option<u64>,
    /// True when the whole folder was downloaded (first sync, or the server
    /// invalidated stored UIDs by changing UIDVALIDITY).
    pub full: bool,
    /// The mailbox's message count (EXISTS) at selection time, so the caller
    /// can detect server-side expunges by comparing against its stored rows.
    pub exists: u32,
}

/// Synchronizes a mailbox over an already-authenticated session.
pub fn fetch_new_on_session(
    session: &mut ImapSession,
    folder: &str,
    known: Option<SyncState>,
    scope: SyncScope,
) -> Result<SyncFetch, Box<dyn Error>> {
    fetch_new_on_session_with_progress(session, folder, known, scope, &mut |_, _| Ok(()))
}

/// Fetches a mailbox and exposes each downloaded batch as soon as it arrives.
/// The callback runs before the next network request, so callers can commit
/// and display large initial synchronizations incrementally.
pub fn fetch_new_on_session_with_progress(
    session: &mut ImapSession,
    folder: &str,
    known: Option<SyncState>,
    scope: SyncScope,
    on_batch: &mut OnBatch,
) -> Result<SyncFetch, Box<dyn Error>> {
    fetch_new_on_session_with_progress_condstore(
        session, folder, known, false, None, scope, None, on_batch,
    )
}

/// CONDSTORE-aware variant. Once a previous mod-sequence is available, only
/// messages whose flags changed after it are returned by the server.
#[expect(clippy::too_many_arguments, reason = "Keep the public imap_client fetch signature stable")]
pub fn fetch_new_on_session_with_progress_condstore(
    session: &mut ImapSession,
    folder: &str,
    known: Option<SyncState>,
    condstore: bool,
    changed_since: Option<u64>,
    scope: SyncScope,
    sync_after: Option<chrono::NaiveDate>,
    on_batch: &mut OnBatch,
) -> Result<SyncFetch, Box<dyn Error>> {
    let mailbox = session.select(folder)?;
    let uidvalidity = mailbox
        .uid_validity
        .ok_or("server reported no UIDVALIDITY")?;
    let total = mailbox.exists;
    crate::debug_log!("{}", crate::labels::diagnostics::messages(folder, total));

    let same_incarnation = known.is_some_and(|state| state.uidvalidity == uidvalidity);
    let highest_modseq = if condstore {
        select_condstore(session, folder)?;
        highest_modseq(session, folder)?
    } else {
        None
    };

    if let Some(state) = known
        && state.uidvalidity != uidvalidity {
            crate::debug_log!("{}", crate::labels::diagnostics::uidvalidity_changed_stored_uids_void(state.uidvalidity, uidvalidity));
        }
    let window = known.filter(|state| state.uidvalidity == uidvalidity);
    let since = sync_after
        .map(|date| format!(" SINCE {}", date.format("%d-%b-%Y")))
        .unwrap_or_default();
    let mut result = match (scope, window) {
        (SyncScope::Latest, Some(state)) => fetch_above_window(
            session,
            state.max_uid,
            uidvalidity,
            changed_since.filter(|_| same_incarnation),
            &since,
            on_batch,
        )?,
        // Nothing usable stored: take the newest messages and leave the
        // rest of the folder to the backfill pass.
        (SyncScope::Latest, None) if !since.is_empty() && total > 0 => {
            let mut uids: Vec<_> = session.uid_search(since.trim_start())?.into_iter().collect();
            uids.sort_unstable();
            let first = uids.len().saturating_sub(LATEST_FIRST_WINDOW as usize);
            let messages = download_uids(session, &uids[first..], uidvalidity, on_batch)?;
            SyncFetch { full: messages.len() == total as usize, messages, ..empty_fetch() }
        }
        (SyncScope::Latest, None) => fetch_first_window(session, total, uidvalidity, on_batch)?,
        (SyncScope::Backfill, Some(state)) => {
            fetch_below_window(session, state.min_uid, uidvalidity, &since, on_batch)?
        }
        // A folder the latest pass has not seeded yet has no window to walk
        // down from. One of its passes will, and this one comes back later.
        (SyncScope::Backfill, None) => empty_fetch(),
    };
    result.uidvalidity = uidvalidity;
    result.highest_modseq = highest_modseq;
    result.exists = total;
    Ok(result)
}

/// Sequence-number ranges covering `first..=last` from the newest message
/// down to the oldest, so the first batch a caller sees is the most recent
/// mail of the range.
fn newest_first_chunks(first: u32, last: u32) -> Vec<(u32, u32)> {
    let mut chunks = Vec::new();
    if first == 0 || last < first {
        return chunks;
    }
    let mut chunk_end = last;
    loop {
        let chunk_start = chunk_end.saturating_sub(FETCH_CHUNK - 1).max(first);
        chunks.push((chunk_start, chunk_end));
        if chunk_start == first {
            return chunks;
        }
        chunk_end = chunk_start - 1;
    }
}

/// A fetch that asked the server for nothing. The caller stamps the mailbox
/// it selected onto it.
fn empty_fetch() -> SyncFetch {
    SyncFetch {
        uidvalidity: 0,
        messages: Vec::new(),
        flag_updates: Vec::new(),
        highest_modseq: None,
        full: false,
        exists: 0,
    }
}

/// The newest messages of a folder the store holds nothing usable for.
///
/// Only [`LATEST_FIRST_WINDOW`] of them: a mailbox of two hundred thousand
/// takes hours to download, and the reader wants today's mail in the list
/// now. What is left below the window is the backfill pass's, which walks
/// down through it on its own connection.
fn fetch_first_window(
    session: &mut ImapSession,
    total: u32,
    uidvalidity: u32,
    on_batch: &mut OnBatch,
) -> Result<SyncFetch, Box<dyn Error>> {
    let first = total.saturating_sub(LATEST_FIRST_WINDOW - 1).max(1);
    let mut fetched = Vec::new();
    for (chunk_start, chunk_end) in newest_first_chunks(first, total) {
        crate::debug_log!("{}", crate::labels::diagnostics::fetching_done(chunk_start, chunk_end, total, fetched.len()));
        let items = session.fetch(
            format!("{chunk_start}:{chunk_end}"),
            "(UID FLAGS RFC822.SIZE BODY.PEEK[])",
        )?;
        let batch_start = fetched.len();
        collect_messages(&items, &mut fetched);
        on_batch(uidvalidity, &fetched[batch_start..])?;
    }
    fetched.sort_by_key(|a| std::cmp::Reverse(a.uid));
    Ok(SyncFetch {
        // The folder is only whole where the window reached its first
        // message; anything below it is still owed.
        full: total > 0 && first == 1,
        messages: fetched,
        ..empty_fetch()
    })
}

/// Mail that arrived above the store's window, plus a bodiless refresh of
/// the flags of everything the store already holds.
///
/// This is the pass a reader waits on: a message delivered a second ago, and
/// a read, a star or a move another client made, both reach the window from
/// here.
fn fetch_above_window(
    session: &mut ImapSession,
    max_uid: u32,
    uidvalidity: u32,
    changed_since: Option<u64>,
    since: &str,
    on_batch: &mut OnBatch,
) -> Result<SyncFetch, Box<dyn Error>> {
    let mut missing = Vec::new();
    if let Some(query) = above_window_query(max_uid) {
        // UID SEARCH avoids assuming UIDs are dense, and the filter handles
        // `UID n:*` returning the highest existing UID when n is past the
        // end of the mailbox.
        missing.extend(
            session
                .uid_search(format!("{query}{since}"))?
                .into_iter()
                .filter(|&uid| uid > max_uid),
        );
    }
    missing.sort_unstable();
    missing.dedup();
    crate::debug_log!("{}", crate::labels::diagnostics::message_s_above_stored_uid(missing.len(), max_uid));
    let fetched = download_uids(session, &missing, uidvalidity, on_batch)?;

    let modifier = changed_since.map(|modseq| format!(" (CHANGEDSINCE {modseq})"));
    match changed_since {
        Some(modseq) => crate::debug_log!("{}", crate::labels::diagnostics::refreshing_flags_changed_since_mod_sequence(modseq, max_uid)),
        None => crate::debug_log!("{}", crate::labels::diagnostics::refreshing_all_stored_flags_uid(max_uid)),
    }
    let mut flag_updates = Vec::new();
    let items = session.uid_fetch(
        format!("1:{max_uid}"),
        format!("(UID FLAGS){}", modifier.as_deref().unwrap_or("")),
    )?;
    for item in items.iter() {
        let Some(uid) = item.uid else { continue };
        flag_updates.push((uid, convert_flags(item.flags())));
    }

    Ok(SyncFetch { messages: fetched, flag_updates, ..empty_fetch() })
}

/// Mail below the store's window: the older half of a folder the first pass
/// left behind, and stores made by the former recent-message sync limit.
///
/// Nothing here is anything a reader is waiting for, so this runs on its own
/// connection and reports no flags — the latest pass refreshes those.
fn fetch_below_window(
    session: &mut ImapSession,
    min_uid: u32,
    uidvalidity: u32,
    since: &str,
    on_batch: &mut OnBatch,
) -> Result<SyncFetch, Box<dyn Error>> {
    let mut missing = Vec::new();
    if let Some(query) = below_window_query(min_uid) {
        missing.extend(
            session
                .uid_search(format!("{query}{since}"))?
                .into_iter()
                .filter(|&uid| uid < min_uid),
        );
    }
    missing.sort_unstable();
    missing.dedup();
    let stride = backfill_stride(&missing);
    crate::debug_log!("{}", crate::labels::diagnostics::message_s_below_stored_uid_taking(missing.len(), min_uid, stride.len()));
    let fetched = download_uids(session, stride, uidvalidity, on_batch)?;
    Ok(SyncFetch { messages: fetched, ..empty_fetch() })
}

/// Downloads the named UIDs in batches, highest UID first, handing each
/// batch to `on_batch` before the next request goes out.
fn download_uids(
    session: &mut ImapSession,
    uids: &[u32],
    uidvalidity: u32,
    on_batch: &mut OnBatch,
) -> Result<Vec<FetchedMessage>, Box<dyn Error>> {
    let mut fetched = Vec::new();
    // rchunks walks the sorted UIDs from the highest down, so the newest of
    // what is missing is stored first.
    for chunk in uids.rchunks(FETCH_CHUNK as usize) {
        let set = uid_set(chunk.iter().copied());
        crate::debug_log!("{}", crate::labels::diagnostics::fetching_missing_done(chunk.len(), uids.len(), fetched.len()));
        let items = session.uid_fetch(set, "(UID FLAGS RFC822.SIZE BODY.PEEK[])")?;
        let batch_start = fetched.len();
        collect_messages(&items, &mut fetched);
        on_batch(uidvalidity, &fetched[batch_start..])?;
    }
    fetched.sort_by_key(|a| std::cmp::Reverse(a.uid));
    Ok(fetched)
}

/// The next stretch to take of what a folder is missing below its window:
/// the highest [`BACKFILL_STRIDE`] of them, since the walk goes downward and
/// `missing` is in ascending order.
fn backfill_stride(missing: &[u32]) -> &[u32] {
    &missing[missing.len().saturating_sub(BACKFILL_STRIDE)..]
}

/// The search that finds mail above the store's window, or `None` where the
/// window already reaches the highest UID a server can assign.
fn above_window_query(max_uid: u32) -> Option<String> {
    max_uid
        .checked_add(1)
        .map(|first_new_uid| format!("UID {first_new_uid}:*"))
}

/// The search that finds mail below the store's window, or `None` where the
/// window already reaches the first UID a server can assign.
fn below_window_query(min_uid: u32) -> Option<String> {
    (min_uid > 1).then(|| format!("UID 1:{}", min_uid - 1))
}

#[cfg(test)]
mod tests {
    use super::{
        above_window_query, backfill_stride, below_window_query, newest_first_chunks, SyncState,
        BACKFILL_STRIDE, FETCH_CHUNK, LATEST_FIRST_WINDOW,
    };

    #[test]
    fn the_two_passes_search_opposite_sides_of_the_stored_window() {
        assert_eq!(above_window_query(66_994).as_deref(), Some("UID 66995:*"));
        assert_eq!(below_window_query(65_495).as_deref(), Some("UID 1:65494"));
    }

    #[test]
    fn a_window_reaching_an_end_of_the_uid_range_searches_past_it_for_nothing() {
        // Nothing is below UID 1, and nothing above the largest UID there is.
        assert_eq!(below_window_query(1), None);
        assert_eq!(above_window_query(u32::MAX), None);
    }

    #[test]
    fn a_first_sync_asks_for_the_newest_messages_first() {
        let total = FETCH_CHUNK * 2 + 7;
        let chunks = newest_first_chunks(1, total);

        // The mailbox's last sequence number is its newest message, so the
        // first batch the store receives is the most recent mail.
        assert_eq!(chunks.first().map(|chunk| chunk.1), Some(total));
        assert_eq!(chunks.last().map(|chunk| chunk.0), Some(1));

        // Descending and contiguous, so every message is asked for once.
        for pair in chunks.windows(2) {
            assert_eq!(pair[0].0, pair[1].1 + 1);
        }
        let covered = chunks
            .iter()
            .map(|(start, end)| end - start + 1)
            .sum::<u32>();
        assert_eq!(covered, total);
        assert!(chunks.iter().all(|(start, end)| end - start < FETCH_CHUNK));
    }

    #[test]
    fn an_empty_mailbox_is_fetched_in_no_round_trip() {
        assert!(newest_first_chunks(1, 0).is_empty());
    }

    #[test]
    fn a_mailbox_smaller_than_one_chunk_is_fetched_whole() {
        assert_eq!(newest_first_chunks(1, 3), [(1, 3)]);
    }

    /// The first pass over an unsynchronized folder stops at the newest
    /// window, so the reader gets a filled list without waiting for a
    /// mailbox of two hundred thousand to come down.
    #[test]
    fn a_first_pass_over_a_large_folder_takes_only_the_newest_window() {
        let total = 200_000;
        let first = total - LATEST_FIRST_WINDOW + 1;
        let chunks = newest_first_chunks(first, total);

        assert_eq!(chunks.first().map(|chunk| chunk.1), Some(total));
        assert_eq!(chunks.last().map(|chunk| chunk.0), Some(first));
        let covered = chunks
            .iter()
            .map(|(start, end)| end - start + 1)
            .sum::<u32>();
        assert_eq!(covered, LATEST_FIRST_WINDOW);
    }

    /// A folder holding less than the window is taken whole, and the pass
    /// says so, since there is nothing below for the backfill to walk to.
    #[test]
    fn a_folder_smaller_than_the_window_starts_at_its_first_message() {
        let total = LATEST_FIRST_WINDOW / 2;
        let first = total.saturating_sub(LATEST_FIRST_WINDOW - 1).max(1);
        assert_eq!(first, 1);
        assert_eq!(newest_first_chunks(first, total).last().map(|c| c.0), Some(1));
    }

    /// The backfill walks downward, so its next stretch is the highest of
    /// what is still missing, and it takes only a stride of them: a folder
    /// of two hundred thousand is not held in memory to be walked.
    #[test]
    fn a_backfill_pass_takes_the_highest_stretch_of_what_is_missing() {
        let missing: Vec<u32> = (1..=(BACKFILL_STRIDE as u32 * 3)).collect();
        let stride = backfill_stride(&missing);

        assert_eq!(stride.len(), BACKFILL_STRIDE);
        assert_eq!(stride.last(), missing.last());
        assert_eq!(stride.first(), Some(&(missing.len() as u32 - BACKFILL_STRIDE as u32 + 1)));
    }

    /// A folder with less than a stride left is finished in one pass.
    #[test]
    fn a_last_short_stretch_is_taken_whole() {
        let missing = [7, 9, 11];
        assert_eq!(backfill_stride(&missing), &missing);
        assert!(backfill_stride(&[]).is_empty());
    }

    #[test]
    fn the_window_a_pass_walks_from_is_the_one_the_store_holds() {
        let stored = crate::store::StoredSyncState { uidvalidity: 7, min_uid: 120, max_uid: 980 };
        let state = SyncState::from(stored);
        assert_eq!(above_window_query(state.max_uid).as_deref(), Some("UID 981:*"));
        assert_eq!(below_window_query(state.min_uid).as_deref(), Some("UID 1:119"));
        assert_eq!(state.uidvalidity, 7);
    }
}
