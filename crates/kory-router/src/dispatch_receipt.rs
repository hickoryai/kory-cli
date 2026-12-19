//! Durable admission of the first ticket-dispatch input named by the ACP host.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use crate::state::DEFERRABLE_BUSY_WAIT;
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
        "accepted"
    } else {
        "proven_unsent"
    };
    update_pending(shard, sid, input_id, status)
}

pub(crate) fn reset(shard: &Path, sid: &str, input_id: &str) -> rusqlite::Result<bool> {
    update_pending(shard, sid, input_id, "fresh")
}

fn update_pending(shard: &Path, sid: &str, input_id: &str, status: &str) -> rusqlite::Result<bool> {
    let conn = open(
        shard,
        OpenFlags::SQLITE_OPEN_READ_WRITE,
        DEFERRABLE_BUSY_WAIT,
    )?;
    Ok(conn.execute(
        "UPDATE first_prompts SET status = ?3
         WHERE session_id = ?1 AND input_id = ?2 AND status = 'pending'",
        params![sid, input_id, status],
    )? == 1)
}

pub(crate) fn status(path: &Path, sid: &str, input_id: &str) -> &'static str {
    let shard = StateLayout::new(path).session_path(sid);
    let status = open(
        &shard,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
        DEFERRABLE_BUSY_WAIT,
    )
    .and_then(|conn| {
        conn.query_row(
            "SELECT status FROM first_prompts WHERE session_id = ?1 AND input_id = ?2",
            params![sid, input_id],
            |row| row.get::<_, String>(0),
        )
    });
    match status.as_deref() {
        Ok("accepted") => "accepted",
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
