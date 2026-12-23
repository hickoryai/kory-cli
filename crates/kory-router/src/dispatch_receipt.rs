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

pub(crate) fn begin(
    shard: &Path,
    sid: &str,
    input_id: &str,
    eligible: bool,
) -> rusqlite::Result<bool> {
    let mut conn = open(
        shard,
        OpenFlags::SQLITE_OPEN_READ_WRITE,
        DEFERRABLE_BUSY_WAIT,
    )?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let first = eligible
        && tx.execute(
            "UPDATE first_prompts SET status = 'pending'
         WHERE session_id = ?1 AND input_id = ?2 AND status = 'fresh'",
            params![sid, input_id],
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
const REOPEN_BUSY_WAIT: Duration = Duration::from_secs(2);

/// Free a claimed input for another attempt, unless `stopped` says so by the
/// time both databases are writable. Only for a failure known to come before
/// any handoff.
///
/// The logged prompt is relabeled first: it stays in the audit log but leaves
/// the conversation, and an interruption between the two writes leaves the
/// input held. This uses its own connections, never the shared state lock.
pub(crate) fn reopen(
    shard: &Path,
    sid: &str,
    input_id: &str,
    stopped: impl Fn() -> bool,
) -> rusqlite::Result<bool> {
    let log = Connection::open_with_flags(shard, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    log.busy_timeout(REOPEN_BUSY_WAIT)?;
    log.execute(
        "UPDATE session_log SET kind = 'unsent_prompt'
         WHERE router_session_id = ?1 AND kind = 'user_prompt'",
        [sid],
    )?;
    let mut conn = open(shard, OpenFlags::SQLITE_OPEN_READ_WRITE, REOPEN_BUSY_WAIT)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if stopped() {
        return Ok(false);
    }
    let freed = tx.execute(
        "UPDATE first_prompts SET status = 'fresh'
         WHERE session_id = ?1 AND input_id = ?2 AND status = 'pending'",
        params![sid, input_id],
    )? == 1;
    tx.commit()?;
    Ok(freed)
}

/// Take back a `reopen` that a Stop overtook.
pub(crate) fn hold(shard: &Path, sid: &str, input_id: &str) -> rusqlite::Result<bool> {
    transition(shard, sid, input_id, "fresh", "pending")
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
