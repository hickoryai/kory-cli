//! Durable admission and delivery of the first ticket-dispatch input named by the ACP host.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use crate::state::{DEFERRABLE_BUSY_WAIT, PersistedSession, StateStore};
use crate::state_layout::StateLayout;

fn receipt_path(shard: &Path) -> PathBuf {
    let mut path = shard.as_os_str().to_owned();
    path.push(".first-prompts");
    path.into()
}

// Rollback journaling lets the local read-only query run without creating WAL files.
fn open(shard: &Path, flags: OpenFlags, wait: Duration) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(receipt_path(shard), flags)?;
    conn.busy_timeout(wait)?;
    Ok(conn)
}

pub(crate) fn track(shard: &Path, sid: &str, input_id: &str) -> rusqlite::Result<()> {
    let conn = open(
        shard,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        DEFERRABLE_BUSY_WAIT,
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS first_prompts (
            session_id TEXT PRIMARY KEY,
            input_id   TEXT,
            status     TEXT NOT NULL
         );",
    )?;
    conn.execute(
        "INSERT INTO first_prompts (session_id, input_id, status) VALUES (?1, ?2, 'fresh')",
        params![sid, input_id],
    )?;
    Ok(())
}

/// `retry` is the offer this process may accept, or `None` after a Stop, which
/// leaves only an input that no launch has claimed.
pub(crate) fn begin(
    shard: &Path,
    sid: &str,
    input_id: &str,
    eligible: bool,
    retry: Option<&str>,
) -> rusqlite::Result<bool> {
    let mut conn = open(
        shard,
        OpenFlags::SQLITE_OPEN_READ_WRITE,
        DEFERRABLE_BUSY_WAIT,
    )?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let retry = retry.filter(|_| offer_stands(shard, sid));
    let first = eligible
        && tx.execute(
            "UPDATE first_prompts SET status = 'pending'
         WHERE session_id = ?1 AND input_id = ?2
           AND (status = 'fresh' OR (?3 IS NOT NULL AND status IN ('retryable', ?3)))",
            params![sid, input_id, retry],
        )? == 1;
    if !first {
        tx.execute(
            "UPDATE first_prompts SET status = 'conflict'
             WHERE session_id = ?1 AND input_id = ?2 AND status = 'proven_unsent'",
            params![sid, input_id],
        )?;
    }
    tx.commit()?;
    Ok(first)
}

pub(crate) fn finish(
    shard: &Path,
    sid: &str,
    input_id: &str,
    accepted: bool,
) -> rusqlite::Result<bool> {
    let status = if accepted {
        "admitted"
    } else {
        "proven_unsent"
    };
    transition(shard, sid, input_id, "pending", status)
}

/// A failed launch has nothing else to do, and giving up costs the input.
const SETTLE_BUSY_WAIT: Duration = Duration::from_secs(2);

/// Record that a claimed input was never sent, unless `stopped` says so by the
/// time both databases are writable. Only for a failure known to come before
/// any handoff. `offer` is a status unique to this attempt and still held: the
/// process that offers the retry may use it, and `offer_retry` opens it to a
/// later process.
///
/// The logged prompt is relabeled first: it stays in the audit log but leaves
/// the conversation, and an interruption between the two writes leaves the
/// input held. This uses its own connections, never the shared state lock.
pub(crate) fn mark_unsent(
    shard: &Path,
    sid: &str,
    input_id: &str,
    offer: &str,
    stopped: impl Fn() -> bool,
) -> rusqlite::Result<bool> {
    let log = Connection::open_with_flags(shard, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    log.busy_timeout(SETTLE_BUSY_WAIT)?;
    log.execute(
        "UPDATE session_log SET kind = 'unsent_prompt'
         WHERE router_session_id = ?1 AND kind = 'user_prompt'",
        [sid],
    )?;
    transition_unless(shard, sid, input_id, "pending", offer, &stopped)
}

/// Publish the offer: `status` reports it and a restarted router accepts it.
/// Only once the reply offering the retry has been sent: until then a restart
/// must find the input held. A late call finds another status once a newer
/// attempt began.
pub(crate) fn offer_retry(
    shard: &Path,
    sid: &str,
    input_id: &str,
    offer: &str,
    stopped: impl Fn() -> bool,
) -> rusqlite::Result<bool> {
    transition_unless(shard, sid, input_id, offer, "retryable", &stopped)
}

/// Whether no Stop was logged since the last failed launch. The log and the
/// receipt are separate files: a Stop that reached either one holds the input,
/// and so does a log that cannot be read.
fn offer_stands(shard: &Path, sid: &str) -> bool {
    let read = || {
        let log = Connection::open_with_flags(shard, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        log.busy_timeout(DEFERRABLE_BUSY_WAIT)?;
        log.query_row(
            "SELECT NOT EXISTS (
                 SELECT 1 FROM session_log
                 WHERE router_session_id = ?1 AND kind = 'client_turn_cancel'
                   AND json_extract(detail, '$.kickoff_stop')
                   AND id > (SELECT coalesce(max(id), 0) FROM session_log
                             WHERE router_session_id = ?1 AND kind = 'unsent_prompt'))",
            [sid],
            |row| row.get(0),
        )
    };
    read().unwrap_or_else(|error: rusqlite::Error| {
        tracing::warn!(%error, session = sid, "cannot rule out a Stop; the kickoff stays held");
        false
    })
}

/// A Stop after a failed launch takes its offer back, published or not.
pub(crate) fn withdraw_retry(shard: &Path, sid: &str, input_id: &str) -> rusqlite::Result<bool> {
    let conn = open(shard, OpenFlags::SQLITE_OPEN_READ_WRITE, SETTLE_BUSY_WAIT)?;
    Ok(conn.execute(
        "UPDATE first_prompts SET status = 'pending'
         WHERE session_id = ?1 AND input_id = ?2
           AND (status = 'retryable' OR status LIKE 'unsent:%')",
        params![sid, input_id],
    )? == 1)
}

fn transition_unless(
    shard: &Path,
    sid: &str,
    input_id: &str,
    from: &str,
    to: &str,
    stopped: &dyn Fn() -> bool,
) -> rusqlite::Result<bool> {
    let mut conn = open(shard, OpenFlags::SQLITE_OPEN_READ_WRITE, SETTLE_BUSY_WAIT)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if stopped() {
        return Ok(false);
    }
    let moved = tx.execute(
        "UPDATE first_prompts SET status = ?3
         WHERE session_id = ?1 AND input_id = ?2 AND status = ?4",
        params![sid, input_id, to, from],
    )? == 1;
    tx.commit()?;
    Ok(moved)
}

pub(crate) fn confirm_delivery(shard: &Path, sid: &str, input_id: &str) -> rusqlite::Result<bool> {
    transition(shard, sid, input_id, "admitted", "delivered")
}

fn transition(
    shard: &Path,
    sid: &str,
    input_id: &str,
    from: &str,
    to: &str,
) -> rusqlite::Result<bool> {
    let conn = open(
        shard,
        OpenFlags::SQLITE_OPEN_READ_WRITE,
        DEFERRABLE_BUSY_WAIT,
    )?;
    Ok(conn.execute(
        "UPDATE first_prompts SET status = ?3
         WHERE session_id = ?1 AND input_id = ?2 AND status = ?4",
        params![sid, input_id, to, from],
    )? == 1)
}

pub(crate) const RESERVED: &str = "session is waiting for its assigned ticket kickoff";
pub(crate) const REPLAY: &str = "input ID is reserved for the assigned ticket kickoff";

pub(crate) fn input_id_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

pub(crate) fn check_queued_input(
    store: &StateStore,
    session: &PersistedSession,
    sid: &str,
    id: &str,
) -> Result<(), &'static str> {
    let Some(reservation) = session.session_config.as_ref().and_then(|config| {
        config
            .get("dispatch_input_id")
            .filter(|value| !value.is_null())
    }) else {
        return Ok(());
    };
    let Some(kickoff) = reservation.as_str() else {
        return Err(RESERVED);
    };
    if id == kickoff {
        return Err(REPLAY);
    }
    if !released(&store.file_for(sid), sid, kickoff) {
        return Err(RESERVED);
    }
    Ok(())
}

fn read_status(
    shard: &Path,
    sid: &str,
    input_id: &str,
    wait: Duration,
) -> rusqlite::Result<String> {
    open(shard, OpenFlags::SQLITE_OPEN_READ_ONLY, wait)?.query_row(
        "SELECT status FROM first_prompts WHERE session_id = ?1 AND input_id = ?2",
        params![sid, input_id],
        |row| row.get(0),
    )
}

pub(crate) fn released(shard: &Path, sid: &str, input_id: &str) -> bool {
    read_status(shard, sid, input_id, Duration::ZERO).is_ok_and(|status| status == "delivered")
}

pub(crate) fn status(path: &Path, sid: &str, input_id: &str) -> &'static str {
    let shard = StateLayout::new(path).session_path(sid);
    let status = read_status(&shard, sid, input_id, DEFERRABLE_BUSY_WAIT);
    match status.as_deref() {
        // Older builds wrote `accepted` on local enqueue alone.
        Ok("delivered") => "accepted",
        Ok("proven_unsent") => "proven_unsent",
        Ok("retryable") if offer_stands(&shard, sid) => "retryable",
        _ => "unknown",
    }
}

pub(crate) fn remove(shard: &Path, sid: &str) {
    if receipt_path(shard).exists()
        && let Err(error) = open(shard, OpenFlags::SQLITE_OPEN_READ_WRITE, Duration::ZERO)
            .and_then(|conn| conn.execute("DELETE FROM first_prompts WHERE session_id = ?1", [sid]))
        && !crate::state::is_busy(&error)
    {
        tracing::warn!(%error, session = sid, "cannot remove first prompt receipt");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A restarted router holds no offer of its own.
    const RESTARTED: Option<&str> = Some("");

    fn conn_status(shard: &Path) -> String {
        read_status(shard, "s", "kick", Duration::ZERO).unwrap()
    }

    /// Attempt A's reply is out, but its write is late: attempt B has already
    /// used the offer, failed, and either been stopped or not replied yet.
    #[test]
    fn a_late_offer_never_opens_a_newer_attempt() {
        for b_stopped in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let shard = dir.path().join("shard.db");
            Connection::open(&shard)
                .unwrap()
                .execute_batch("CREATE TABLE session_log (id INTEGER PRIMARY KEY, router_session_id TEXT,\n                     kind TEXT, detail TEXT)")
                .unwrap();
            let start = |retry| begin(&shard, "s", "kick", true, retry).unwrap();
            let fail = |offer, stopped| mark_unsent(&shard, "s", "kick", offer, || stopped);
            let publish = |offer| offer_retry(&shard, "s", "kick", offer, || false).unwrap();
            track(&shard, "s", "kick").unwrap();

            assert!(start(RESTARTED));
            assert!(fail("unsent:a", false).unwrap());
            assert!(start(Some("unsent:a")));
            assert_eq!(fail("unsent:b", b_stopped).unwrap(), !b_stopped);

            assert!(!publish("unsent:a"), "the older offer is void");
            assert!(!start(RESTARTED), "a restarted router refuses the input");
            assert!(!start(Some("unsent:a")), "the older offer admits nothing");

            // B's own offer still works once B has replied.
            assert_eq!(publish("unsent:b"), !b_stopped);
            let published = conn_status(&shard);
            assert_eq!(published == "retryable", !b_stopped, "{published}");
            assert_eq!(start(RESTARTED), !b_stopped);
        }
    }
}
