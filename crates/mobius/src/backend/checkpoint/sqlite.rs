//! Durable SQLite checkpoint storage.

use crate::SessionId;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::Connection;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension;
use rusqlite::Transaction;
use rusqlite::TransactionBehavior;
use rusqlite::{params, params_from_iter};
use serde_json::Value;

use super::Checkpoint;
use super::CheckpointStore;
use super::EventPage;
use super::EventPageRequest;
use super::ExecutionPage;
use super::ExecutionPageRequest;
use super::ExecutionRecord;
use super::ExecutionStats;
use super::JournalEvent;
use super::NotificationCommit;
use super::SessionCursor;
use super::SessionPage;
use super::SessionPageRequest;
use super::SessionSummary;
use super::TimestampedEvent;
use super::TranscriptBatch;
use super::TranscriptPage;
use super::TranscriptPageRequest;
use super::ValidatedCheckpoint;
use super::validate_session_context;
use crate::BoxFuture;
use crate::Error;
use crate::Result;
use crate::protocol::Event;
use crate::protocol::SessionContext;

mod event_journal;
mod format;

pub use format::SqliteFormat;

use self::event_journal::store_event;

mod context_store;

use context_store::{
    ContextCache, DecodedHeader, Header, append_context, context_count, load_context,
    prepare_append, sqlite_integer,
};

/// SQLite file identity for session checkpoints and their journals.
pub const CHECKPOINT_DATABASE: SqliteFormat = SqliteFormat::new(*b"MBCP");
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

impl rusqlite::ToSql for SessionId {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl rusqlite::types::FromSql for SessionId {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        Self::new(value.as_str()?)
            .map_err(|error| rusqlite::types::FromSqlError::Other(Box::new(error)))
    }
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS middleware_state (
    scope TEXT NOT NULL,
    key TEXT NOT NULL,
    value_json TEXT NOT NULL,
    PRIMARY KEY (scope, key)
);
CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    parent_session_id TEXT REFERENCES sessions(session_id),
    parent_sequence INTEGER CHECK (parent_sequence IS NULL OR parent_sequence >= 0),
    latest_sequence INTEGER NOT NULL CHECK (latest_sequence >= 0),
    latest_event_sequence INTEGER NOT NULL DEFAULT 0 CHECK (latest_event_sequence >= 0),
    latest_checkpoint_json TEXT NOT NULL,
    context_epoch INTEGER NOT NULL CHECK (context_epoch >= 0),
    context_count INTEGER NOT NULL CHECK (context_count >= 0),
    session_context_json TEXT NOT NULL,
    execution_stats_json TEXT NOT NULL,
    catalog_visible INTEGER NOT NULL CHECK (catalog_visible IN (0, 1)),
    first_user_message TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    CHECK ((parent_session_id IS NULL) = (parent_sequence IS NULL))
);
CREATE TABLE IF NOT EXISTS context_items (
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    epoch INTEGER NOT NULL CHECK (epoch >= 0),
    item_index INTEGER NOT NULL CHECK (item_index >= 0),
    item_json TEXT NOT NULL,
    PRIMARY KEY (session_id, epoch, item_index)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS transcript_delta (
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    sequence INTEGER NOT NULL CHECK (sequence >= 0),
    items_json TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY (session_id, sequence)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS message_receipts (
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    submission_id TEXT NOT NULL,
    PRIMARY KEY (session_id, submission_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS execution_journal (
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    sequence INTEGER NOT NULL CHECK (sequence >= 0),
    record_json TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL CHECK (started_at_ms >= 0),
    PRIMARY KEY (session_id, sequence)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS event_journal (
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    sequence INTEGER NOT NULL CHECK (sequence > 0),
    recorded_at_ms INTEGER NOT NULL CHECK (recorded_at_ms >= 0),
    event_kind TEXT NOT NULL,
    model_step_id TEXT,
    stream_phase TEXT,
    delta_bytes INTEGER CHECK (delta_bytes IS NULL OR delta_bytes >= 0),
    event_json TEXT NOT NULL,
    stream_metrics_json TEXT NOT NULL,
    PRIMARY KEY (session_id, sequence)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS sessions_recent_idx
    ON sessions(updated_at DESC, latest_sequence DESC, session_id DESC);
CREATE INDEX IF NOT EXISTS execution_journal_recent_idx
    ON execution_journal(started_at_ms DESC, session_id DESC, sequence DESC);
CREATE INDEX IF NOT EXISTS event_journal_step_idx
    ON event_journal(session_id, model_step_id, event_kind);
CREATE INDEX IF NOT EXISTS sessions_parent_idx
    ON sessions(parent_session_id);
CREATE INDEX IF NOT EXISTS event_journal_kind_idx
    ON event_journal(session_id, event_kind, sequence);
";

/// Stores latest checkpoints, transcripts, and middleware state in SQLite.
pub struct SqliteCheckpoint {
    path: Arc<Path>,
    connection: Arc<Mutex<CachedConnection>>,
}

impl std::fmt::Debug for SqliteCheckpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteCheckpoint")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// The store's one warm connection. Writers queue for it, since SQLite admits one writer
/// anyway and only this connection holds the context hints; readers never wait for it.
struct CachedConnection {
    connection: Connection,
    context: HashMap<SessionId, ContextCache>,
}

/// Locks the warm connection, returning `Ok(None)` only when a non-waiting reader observes
/// contention. A poisoned lock fails the operation rather than silently bypassing it.
fn warm_connection(
    connection: &Mutex<CachedConnection>,
    wait: bool,
) -> Result<Option<MutexGuard<'_, CachedConnection>>> {
    if wait {
        connection
            .lock()
            .map(Some)
            .map_err(|_poisoned| Error::Poisoned("SQLite checkpoint connection"))
    } else {
        match connection.try_lock() {
            Ok(guard) => Ok(Some(guard)),
            Err(std::sync::TryLockError::WouldBlock) => Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                Err(Error::Poisoned("SQLite checkpoint connection"))
            }
        }
    }
}

impl SqliteCheckpoint {
    #[cfg(test)]
    pub(crate) fn temporary() -> (tempfile::TempDir, Self) {
        let directory = tempfile::tempdir().expect("checkpoint directory");
        let store =
            Self::new(directory.path().join("checkpoints.sqlite3")).expect("checkpoint store");
        (directory, store)
    }

    /// Opens or creates a durable checkpoint database.
    /// # Errors
    ///
    /// Returns an error if configuration is invalid or a required resource cannot be initialized.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        prepare_path(&path)?;
        let mut connection = Connection::open(&path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        let initialized = CHECKPOINT_DATABASE.initialized(&connection)?;
        configure_connection(&connection)?;
        if !initialized {
            // auto_vacuum must be chosen before WAL initializes a new database header.
            connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
            CHECKPOINT_DATABASE.initialize(&mut connection, SCHEMA)?;
        }
        let journal_mode: String =
            connection.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(Error::Checkpoint(format!(
                "SQLite could not enable WAL mode: {journal_mode}"
            )));
        }
        Ok(Self {
            path: path.into(),
            connection: Arc::new(Mutex::new(CachedConnection {
                connection,
                context: HashMap::new(),
            })),
        })
    }

    /// Reads on the warm connection, or on a fresh one while the warm one is busy.
    async fn run<T>(
        &self,
        operation: impl FnOnce(&mut Connection, &mut HashMap<SessionId, ContextCache>) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        self.on_worker(false, operation).await
    }

    /// Writes on the warm connection, waiting on a blocking worker until it is free.
    /// The caller's cancellation does not interrupt a worker that already started.
    async fn write<T>(
        &self,
        operation: impl FnOnce(&mut Connection, &mut HashMap<SessionId, ContextCache>) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        self.on_worker(true, operation).await
    }

    async fn on_worker<T>(
        &self,
        wait: bool,
        operation: impl FnOnce(&mut Connection, &mut HashMap<SessionId, ContextCache>) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        let path = Arc::clone(&self.path);
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || match warm_connection(&connection, wait)? {
            Some(mut cached) => {
                let CachedConnection {
                    connection,
                    context,
                } = &mut *cached;
                operation(connection, context)
            }
            None => operation(&mut open_existing_connection(&path)?, &mut HashMap::new()),
        })
        .await
        .map_err(|error| Error::Checkpoint(format!("SQLite worker failed: {error}")))?
    }
}

impl CheckpointStore for SqliteCheckpoint {
    fn context_epoch<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<Option<u64>>> {
        let session_id = session_id.share();
        Box::pin(self.run(move |connection, _cache| {
            let epoch: Option<i64> = connection
                .prepare_cached("SELECT context_epoch FROM sessions WHERE session_id = ?1")?
                .query_row([session_id], |row| row.get(0))
                .optional()?;
            epoch
                .map(|value| {
                    u64::try_from(value).map_err(|error| {
                        Error::Checkpoint(format!("session context_epoch is negative: {error}"))
                    })
                })
                .transpose()
        }))
    }

    fn message_accepted<'a>(
        &'a self,
        session_id: &'a SessionId,
        submission_id: &'a str,
    ) -> BoxFuture<'a, Result<bool>> {
        let session_id = session_id.share();
        let submission_id = submission_id.to_owned();
        Box::pin(self.run(move |connection, _cache| {
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM message_receipts WHERE session_id = ?1 AND submission_id = ?2)",
                params![session_id, submission_id],
                |row| row.get(0),
            )?)
        }))
    }

    fn load<'a>(&'a self, session_id: &'a SessionId) -> BoxFuture<'a, Result<Option<Checkpoint>>> {
        let session_id = session_id.share();
        Box::pin(self.run(move |connection, cache| {
            let transaction = connection.transaction()?;
            let data_version =
                transaction.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
            let row = transaction
                .query_row(
                    "SELECT latest_sequence, latest_checkpoint_json, context_epoch, context_count
                 FROM sessions WHERE session_id = ?1",
                    [&session_id],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, i64>(3)?,
                        ))
                    },
                )
                .optional()?;
            let checkpoint = row
                .map(|(sequence, json, epoch, count)| {
                    let mut checkpoint = decode_checkpoint(&session_id, sequence, &json)?;
                    if sqlite_integer(checkpoint.context_epoch, "context epoch")? != epoch {
                        return Err(Error::Checkpoint(
                            "checkpoint context epoch does not match its index".into(),
                        ));
                    }
                    checkpoint.context = load_context(&transaction, &session_id, epoch, count)?;
                    Ok(checkpoint)
                })
                .transpose()?;
            transaction.commit()?;
            if let Some(checkpoint) = &checkpoint {
                ContextCache::record(cache, checkpoint, data_version);
            }
            Ok(checkpoint)
        }))
    }

    fn delete_sessions<'a>(&'a self, session_ids: &'a [SessionId]) -> BoxFuture<'a, Result<bool>> {
        let roots = session_ids.iter().map(SessionId::share).collect::<Vec<_>>();
        Box::pin(self.write(move |connection, cache| {
            if roots.is_empty() {
                return Ok(true);
            }
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let placeholders = std::iter::repeat_n("?", roots.len())
                .collect::<Vec<_>>()
                .join(", ");
            let session_tree = format!(
                "WITH RECURSIVE session_tree(session_id) AS (
                     SELECT session_id FROM sessions WHERE session_id IN ({placeholders})
                     UNION
                     SELECT child.session_id
                     FROM sessions AS child
                     JOIN session_tree AS parent
                       ON child.parent_session_id = parent.session_id
                 )"
            );
            let session_ids = {
                let mut statement = transaction.prepare_cached(&format!(
                    "{session_tree} SELECT session_id FROM session_tree"
                ))?;
                statement
                    .query_map(params_from_iter(&roots), |row| row.get::<_, SessionId>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            let requested = roots.iter().map(SessionId::as_str).collect::<BTreeSet<_>>();
            let found = session_ids
                .iter()
                .map(SessionId::as_str)
                .collect::<BTreeSet<_>>();
            if !requested.is_subset(&found) {
                return Ok(false);
            }
            for id in &session_ids {
                transaction.execute("DELETE FROM middleware_state WHERE scope = ?1", [id])?;
            }
            let deleted = transaction.execute(
                &format!(
                    "{session_tree}
                     DELETE FROM sessions
                     WHERE session_id IN (SELECT session_id FROM session_tree)"
                ),
                params_from_iter(&roots),
            )?;
            if deleted != session_ids.len() {
                return Err(Error::Checkpoint(
                    "session tree changed during deletion".into(),
                ));
            }
            reclaim_pages(&transaction)?;
            transaction.commit()?;
            // This connection's own writes do not change SQLite data_version.
            for session_id in &session_ids {
                cache.remove(session_id.as_str());
            }
            Ok(true)
        }))
    }

    fn save_with_events(
        &self,
        checkpoint: ValidatedCheckpoint,
        transcript_delta: Vec<Arc<Value>>,
        execution: Option<ExecutionRecord>,
        events: Vec<TimestampedEvent>,
    ) -> BoxFuture<'_, Result<Vec<JournalEvent>>> {
        Box::pin(self.write(move |connection, cache| {
            if let Some(execution) = &execution {
                validate_execution(&checkpoint, execution)?;
            }
            let sequence = i64::try_from(checkpoint.sequence).map_err(|error| {
                Error::Checkpoint(format!(
                    "checkpoint sequence exceeds SQLite INTEGER: {error}"
                ))
            })?;
            let checkpoint_json = serde_json::to_string(&Header(&checkpoint))?;
            let session_context_json = serde_json::to_string(&checkpoint.session_context)?;
            let execution_stats_json = serde_json::to_string(&checkpoint.execution_stats)?;
            let transcript_json = (!transcript_delta.is_empty())
                .then(|| serde_json::to_string(&transcript_delta))
                .transpose()?;
            let execution_json = execution.as_ref().map(serde_json::to_string).transpose()?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let data_version =
                transaction.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
            let (context_start, context_rewritten) = prepare_append(
                &transaction,
                &checkpoint,
                cache.get(&checkpoint.session_id),
                data_version,
            )?;
            let receipted = cache
                .get(&checkpoint.session_id)
                .and_then(|cache| cache.durable_receipts(data_version));
            store_checkpoint(
                &transaction,
                &checkpoint,
                sequence,
                receipted,
                SerializedCheckpoint {
                    checkpoint: &checkpoint_json,
                    session_context: &session_context_json,
                    execution_stats: &execution_stats_json,
                    transcript: transcript_json.as_deref(),
                    execution: execution
                        .as_ref()
                        .zip(execution_json.as_deref())
                        .map(|(record, json)| (record.started_at_ms, json)),
                },
            )?;
            append_context(&transaction, &checkpoint, context_start)?;
            let records = events
                .into_iter()
                .map(|event| {
                    store_event(
                        &transaction,
                        &checkpoint.session_id,
                        event,
                        Some((sequence, &transcript_delta)),
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            if context_rewritten {
                reclaim_pages(&transaction)?;
            }
            transaction.commit()?;
            ContextCache::record(cache, &checkpoint, data_version);
            ContextCache::record_receipts(cache, &checkpoint);
            Ok(records)
        }))
    }

    fn append_event<'a>(
        &'a self,
        session_id: &'a SessionId,
        recorded_at_ms: i64,
        event: Event,
    ) -> BoxFuture<'a, Result<JournalEvent>> {
        let session_id = session_id.share();
        let event = TimestampedEvent {
            recorded_at_ms,
            event,
        };
        Box::pin(self.write(move |connection, _cache| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let record = store_event(&transaction, &session_id, event, None)?;
            transaction.commit()?;
            Ok(record)
        }))
    }

    fn save_assistant_notification(
        &self,
        checkpoint: ValidatedCheckpoint,
        transcript_delta: Vec<Arc<Value>>,
        delivery_id: Arc<str>,
        event: TimestampedEvent,
    ) -> BoxFuture<'_, Result<NotificationCommit>> {
        Box::pin(self.write(move |connection, cache| {
            let sequence = i64::try_from(checkpoint.sequence).map_err(|error| {
                Error::Checkpoint(format!(
                    "checkpoint sequence exceeds SQLite INTEGER: {error}"
                ))
            })?;
            let checkpoint_json = serde_json::to_string(&Header(&checkpoint))?;
            let session_context_json = serde_json::to_string(&checkpoint.session_context)?;
            let execution_stats_json = serde_json::to_string(&checkpoint.execution_stats)?;
            let transcript_json = (!transcript_delta.is_empty())
                .then(|| serde_json::to_string(&transcript_delta))
                .transpose()?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let already_delivered: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM message_receipts WHERE session_id = ?1 AND submission_id = ?2)",
                params![checkpoint.session_id, delivery_id],
                |row| row.get(0),
            )?;
            if already_delivered {
                let existing = transaction
                    .query_row(
                        "SELECT sequence FROM event_journal
                         WHERE session_id = ?1 AND event_kind = 'assistant_message' AND model_step_id = ?2
                         ORDER BY sequence DESC LIMIT 1",
                        params![checkpoint.session_id, delivery_id],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                let sequence = u64::try_from(existing).map_err(|error| {
                    Error::Checkpoint(format!("event journal sequence became negative: {error}"))
                })?;
                return Ok(NotificationCommit::AlreadyDelivered { sequence });
            }
            let data_version =
                transaction.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
            let (context_start, context_rewritten) = prepare_append(
                &transaction,
                &checkpoint,
                cache.get(&checkpoint.session_id),
                data_version,
            )?;
            let receipted = cache
                .get(&checkpoint.session_id)
                .and_then(|cache| cache.durable_receipts(data_version));
            store_checkpoint(
                &transaction,
                &checkpoint,
                sequence,
                receipted,
                SerializedCheckpoint {
                    checkpoint: &checkpoint_json,
                    session_context: &session_context_json,
                    execution_stats: &execution_stats_json,
                    transcript: transcript_json.as_deref(),
                    execution: None,
                },
            )?;
            append_context(&transaction, &checkpoint, context_start)?;
            transaction
                .prepare_cached(
                    "INSERT OR IGNORE INTO message_receipts (session_id, submission_id) VALUES (?1, ?2)",
                )?
                .execute(params![checkpoint.session_id, delivery_id])?;
            let record = store_event(
                &transaction,
                &checkpoint.session_id,
                event,
                Some((sequence, &transcript_delta)),
            )?;
            if context_rewritten {
                reclaim_pages(&transaction)?;
            }
            transaction.commit()?;
            ContextCache::record(cache, &checkpoint, data_version);
            ContextCache::record_receipts(cache, &checkpoint);
            Ok(NotificationCommit::Committed(Box::new(record)))
        }))
    }

    fn latest_user_message_sequence<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<u64>> {
        let session_id = session_id.share();
        Box::pin(self.run(move |connection, _cache| {
            let latest: i64 = connection.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM event_journal
                 WHERE session_id = ?1 AND event_kind = 'message'
                   AND json_extract(event_json, '$.event.msg.author.type') = 'user'",
                [&session_id],
                |row| row.get(0),
            )?;
            u64::try_from(latest).map_err(|error| {
                Error::Checkpoint(format!("event journal sequence became negative: {error}"))
            })
        }))
    }

    fn event_page<'a>(
        &'a self,
        session_id: &'a SessionId,
        request: EventPageRequest,
    ) -> BoxFuture<'a, Result<EventPage>> {
        let session_id = session_id.share();
        Box::pin(async move {
            let (query_limit, last_sequence) =
                page_bounds("event journal", request.limit, request.before_sequence)?;
            self.run(move |connection, _cache| {
                // Event references and transcript payloads must share one read snapshot.
                let transaction = connection.transaction()?;
                let connection = &transaction;
                let latest_sequence = connection
                    .query_row(
                        "SELECT latest_event_sequence FROM sessions WHERE session_id = ?1",
                        [&session_id],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
                    .ok_or_else(|| {
                        Error::Checkpoint("event journal session does not exist".into())
                    })?;
                let latest_sequence = u64::try_from(latest_sequence).map_err(|error| {
                    Error::Checkpoint(format!("event journal sequence became negative: {error}"))
                })?;
                let mut statement = connection.prepare_cached(
                    "SELECT sequence, recorded_at_ms, event_json, stream_metrics_json
                     FROM event_journal
                     WHERE session_id = ?1
                       AND sequence <= ?2
                     ORDER BY sequence DESC
                     LIMIT ?3",
                )?;
                let (events, next_before_sequence) = sequence_page(
                    statement.query(params![session_id, last_sequence, query_limit])?,
                    request.limit,
                    "event journal",
                    |row, sequence| decode_journal_event(connection, &session_id, row, sequence),
                )?;
                Ok(EventPage {
                    latest_sequence,
                    events,
                    next_before_sequence,
                })
            })
            .await
        })
    }

    fn events_after<'a>(
        &'a self,
        session_id: &'a SessionId,
        after_sequence: u64,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<JournalEvent>>> {
        let session_id = session_id.share();
        Box::pin(async move {
            if limit == 0 {
                return Err(Error::Checkpoint(
                    "event catch-up limit must be positive".into(),
                ));
            }
            let after_sequence = i64::try_from(after_sequence).map_err(|error| {
                Error::Checkpoint(format!("event cursor exceeds SQLite INTEGER: {error}"))
            })?;
            let limit = i64::try_from(limit).map_err(|error| {
                Error::Checkpoint(format!("event limit exceeds SQLite INTEGER: {error}"))
            })?;
            self.run(move |connection, _cache| {
                // Event references and transcript payloads must share one read snapshot.
                let transaction = connection.transaction()?;
                let connection = &transaction;
                let mut statement = connection.prepare_cached(
                    "SELECT sequence, recorded_at_ms, event_json, stream_metrics_json FROM event_journal
                     WHERE session_id = ?1 AND sequence > ?2 ORDER BY sequence ASC LIMIT ?3"
                )?;
                let mut rows = statement.query(params![session_id, after_sequence, limit])?;
                let mut events = Vec::new();
                while let Some(row) = rows.next()? {
                    events.push(decode_journal_event(connection, &session_id, row, row_sequence(row, "event journal")?)?);
                }
                Ok(events)
            }).await
        })
    }

    fn session_summary<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<Option<SessionSummary>>> {
        let session_id = session_id.share();
        Box::pin(self.run(move |connection, _cache| load_session_summary(connection, &session_id)))
    }

    fn list_sessions_page(
        &self,
        request: SessionPageRequest,
    ) -> BoxFuture<'_, Result<SessionPage>> {
        Box::pin(async move {
            let query_limit = page_limit("session", request.limit)?;
            if let Some(owner_id) = &request.owner_id {
                crate::validate_identifier(
                    "session owner filter",
                    owner_id,
                    crate::MAX_IDENTIFIER_BYTES,
                )
                .map_err(|error| match error {
                    Error::Invalid(message) => Error::Checkpoint(message),
                    error => error,
                })?;
            }
            let (cursor_updated_at, cursor_sequence, cursor_session_id) = match request.cursor {
                Some(cursor) => (
                    Some(cursor.updated_at),
                    Some(i64::try_from(cursor.sequence).map_err(|error| {
                        Error::Checkpoint(format!(
                            "session cursor sequence exceeds SQLite INTEGER: {error}"
                        ))
                    })?),
                    Some(cursor.session_id),
                ),
                None => (None, None, None),
            };
            self.run(move |connection, _cache| {
                let cursor_filter = if cursor_updated_at.is_some() {
                    "AND (updated_at, latest_sequence, session_id) < (?1, ?2, ?3)"
                } else {
                    ""
                };
                let mut statement = connection.prepare_cached(&format!(
                    "SELECT {SESSION_COLUMNS}
                     FROM sessions
                     WHERE (?5 IS NULL OR json_extract(session_context_json, '$.owner_id') = ?5)
                       {cursor_filter}
                     ORDER BY updated_at DESC, latest_sequence DESC, session_id DESC
                     LIMIT ?4"
                ))?;
                let mut rows = statement.query(params![
                    cursor_updated_at,
                    cursor_sequence,
                    cursor_session_id,
                    query_limit,
                    request.owner_id
                ])?;
                let mut sessions = Vec::new();
                while let Some(row) = rows.next()? {
                    sessions.push(session_summary_row(row)?);
                }
                let has_more = sessions.len() > request.limit;
                sessions.truncate(request.limit);
                let next_cursor = has_more
                    .then(|| sessions.last().map(session_cursor))
                    .flatten();
                Ok(SessionPage {
                    sessions,
                    next_cursor,
                })
            })
            .await
        })
    }

    fn transcript_page<'a>(
        &'a self,
        session_id: &'a SessionId,
        request: TranscriptPageRequest,
    ) -> BoxFuture<'a, Result<TranscriptPage>> {
        let session_id = session_id.share();
        Box::pin(async move {
            let (query_limit, last_sequence) =
                page_bounds("transcript", request.max_batches, request.before_sequence)?;
            self.run(move |connection, _cache| {
                let mut statement = connection.prepare_cached(
                    "SELECT sequence, created_at, items_json
                     FROM transcript_delta
                     WHERE session_id = ?1
                       AND sequence <= ?2
                     ORDER BY sequence DESC
                     LIMIT ?3",
                )?;
                let (batches, next_before_sequence) = sequence_page(
                    statement.query(params![session_id, last_sequence, query_limit])?,
                    request.max_batches,
                    "transcript",
                    |row, sequence| {
                        Ok(TranscriptBatch {
                            sequence,
                            created_at: row.get(1)?,
                            items: serde_json::from_str(row_text(row, 2)?)?,
                        })
                    },
                )?;
                Ok(TranscriptPage {
                    batches,
                    next_before_sequence,
                })
            })
            .await
        })
    }

    fn execution_page<'a>(
        &'a self,
        session_id: &'a SessionId,
        request: ExecutionPageRequest,
    ) -> BoxFuture<'a, Result<ExecutionPage>> {
        let session_id = session_id.share();
        Box::pin(async move {
            let (query_limit, last_sequence) =
                page_bounds("execution", request.limit, request.before_sequence)?;
            self.run(move |connection, _cache| {
                let mut statement = connection.prepare_cached(
                    "SELECT sequence, record_json
                     FROM execution_journal
                     WHERE session_id = ?1
                       AND sequence <= ?2
                     ORDER BY sequence DESC
                     LIMIT ?3",
                )?;
                let (executions, next_before_sequence) = sequence_page(
                    statement.query(params![session_id, last_sequence, query_limit])?,
                    request.limit,
                    "execution",
                    |row, _| decode_execution(row_text(row, 1)?),
                )?;
                Ok(ExecutionPage {
                    executions,
                    next_before_sequence,
                })
            })
            .await
        })
    }

    fn fork<'a>(
        &'a self,
        parent_session_id: &'a SessionId,
        parent_sequence: u64,
        checkpoint: Checkpoint,
    ) -> BoxFuture<'a, Result<SessionSummary>> {
        let parent_session_id = parent_session_id.share();
        let parent_sequence = i64::try_from(parent_sequence);
        let sequence = i64::try_from(checkpoint.sequence);
        let clean = checkpoint.sequence == 0
            && checkpoint.active_execution.is_none()
            && checkpoint.pending_approval.is_none()
            && checkpoint.pending_messages.is_empty();
        let validation = checkpoint.validate();
        let catalog_visible = checkpoint.catalog_visible;
        Box::pin(async move {
            if parent_session_id == checkpoint.session_id {
                return Err(Error::Checkpoint("a session cannot fork itself".into()));
            }
            if !clean {
                return Err(Error::Checkpoint(
                    "a fork must begin at a clean sequence-zero checkpoint".into(),
                ));
            }
            let parent_sequence = parent_sequence.map_err(|error| {
                Error::Checkpoint(format!("parent sequence exceeds SQLite INTEGER: {error}"))
            })?;
            let sequence = sequence.map_err(|error| {
                Error::Checkpoint(format!(
                    "checkpoint sequence exceeds SQLite INTEGER: {error}"
                ))
            })?;
            validation?;
            self.write(move |connection, cache| {
                let session_id = &checkpoint.session_id;
                let checkpoint_json = serde_json::to_string(&Header(&checkpoint))?;
                let session_context_json = serde_json::to_string(&checkpoint.session_context)?;
                let execution_stats_json = serde_json::to_string(&checkpoint.execution_stats)?;
                let context_json = (!checkpoint.context.is_empty())
                    .then(|| serde_json::to_string(&checkpoint.context))
                    .transpose()?;
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let data_version =
                    transaction.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
                let durable_parent = transaction
                    .query_row(
                        "SELECT latest_sequence FROM sessions WHERE session_id = ?1",
                        [&parent_session_id],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
                    .ok_or_else(|| Error::Checkpoint("fork parent does not exist".into()))?;
                if parent_sequence > durable_parent {
                    return Err(Error::Checkpoint(
                        "fork point is newer than the parent checkpoint".into(),
                    ));
                }
                transaction.execute(
                    "INSERT INTO sessions (
                         session_id, parent_session_id, parent_sequence, latest_sequence,
                         latest_checkpoint_json, session_context_json, catalog_visible,
                         first_user_message, execution_stats_json, context_epoch, context_count
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        session_id,
                        parent_session_id,
                        parent_sequence,
                        sequence,
                        checkpoint_json,
                        session_context_json,
                        catalog_visible,
                        checkpoint.first_user_message,
                        execution_stats_json,
                        sqlite_integer(checkpoint.context_epoch, "context epoch")?,
                        context_count(&checkpoint)?,
                    ],
                )?;
                append_context(&transaction, &checkpoint, 0)?;
                if let Some(context_json) = context_json {
                    transaction.execute(
                        "INSERT INTO transcript_delta (session_id, sequence, items_json)
                         VALUES (?1, ?2, ?3)",
                        params![session_id, sequence, context_json,],
                    )?;
                }
                let summary = load_session_summary(&transaction, session_id)?
                    .ok_or_else(|| Error::Checkpoint("forked session was not stored".into()))?;
                transaction.commit()?;
                ContextCache::record(cache, &checkpoint, data_version);
                Ok(summary)
            })
            .await
        })
    }

    fn session_metadata<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<Option<std::collections::BTreeMap<String, Value>>>> {
        let session_id = session_id.share();
        Box::pin(self.run(move |connection, _cache| {
            let metadata = connection.query_row(
                "SELECT json_extract(latest_checkpoint_json, '$.metadata') FROM sessions WHERE session_id = ?1",
                [&session_id], |row| row.get::<_, String>(0),
            ).optional()?;
            metadata.map(|json| serde_json::from_str(&json).map_err(Into::into)).transpose()
        }))
    }

    fn load_state<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>>> {
        let scope = scope.to_owned();
        let key = key.to_owned();
        Box::pin(self.run(move |connection, _cache| {
            let json = connection
                .query_row(
                    "SELECT value_json FROM middleware_state WHERE scope = ?1 AND key = ?2",
                    params![scope, key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            Ok(json.as_deref().map(serde_json::from_str).transpose()?)
        }))
    }

    fn save_state<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        value: &'a Value,
    ) -> BoxFuture<'a, Result<()>> {
        let scope = scope.to_owned();
        let key = key.to_owned();
        let json = serde_json::to_string(value);
        Box::pin(self.write(move |connection, _cache| {
            let json = json?;
            connection.execute(
                "INSERT INTO middleware_state (scope, key, value_json)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(scope, key) DO UPDATE SET value_json = excluded.value_json",
                params![scope, key, json],
            )?;
            Ok(())
        }))
    }
}

fn open_existing_connection(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    configure_connection(&connection)?;
    Ok(connection)
}

fn configure_connection(connection: &Connection) -> Result<()> {
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    connection.pragma_update(None, "journal_size_limit", 64 * 1024 * 1024)?;
    Ok(())
}

fn reclaim_pages(transaction: &Transaction<'_>) -> Result<()> {
    let mut statement = transaction.prepare_cached("PRAGMA incremental_vacuum(64)")?;
    let mut rows = statement.query([])?;
    // SQLite returns one row per reclaimed page; execute_batch stops after the first.
    while rows.next()?.is_some() {}
    Ok(())
}

#[derive(Clone, Copy)]
struct SerializedCheckpoint<'a> {
    checkpoint: &'a str,
    session_context: &'a str,
    execution_stats: &'a str,
    transcript: Option<&'a str>,
    execution: Option<(i64, &'a str)>,
}

fn store_checkpoint(
    transaction: &Transaction<'_>,
    checkpoint: &Checkpoint,
    sequence: i64,
    receipted: Option<&HashSet<Arc<str>>>,
    serialized: SerializedCheckpoint<'_>,
) -> Result<()> {
    let changed = transaction.prepare_cached(
        "INSERT INTO sessions (
             session_id, latest_sequence, latest_checkpoint_json, session_context_json,
             execution_stats_json, catalog_visible, first_user_message, context_epoch, context_count
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(session_id) DO UPDATE SET
             latest_sequence = excluded.latest_sequence,
             latest_checkpoint_json = excluded.latest_checkpoint_json,
             context_epoch = excluded.context_epoch,
             context_count = excluded.context_count,
             session_context_json = excluded.session_context_json,
             execution_stats_json = excluded.execution_stats_json,
             catalog_visible = excluded.catalog_visible,
             first_user_message = COALESCE(sessions.first_user_message, excluded.first_user_message),
             updated_at = unixepoch()
         WHERE excluded.latest_sequence > sessions.latest_sequence")?.execute(
        params![
            checkpoint.session_id,
            sequence,
            serialized.checkpoint,
            serialized.session_context,
            serialized.execution_stats,
            checkpoint.catalog_visible,
            checkpoint.first_user_message,
            sqlite_integer(checkpoint.context_epoch, "context epoch")?,
            context_count(checkpoint)?,
        ],
    )?;
    if changed == 0 {
        return Err(Error::Checkpoint(
            "checkpoint sequence did not advance".into(),
        ));
    }
    let new_messages = checkpoint
        .pending_messages
        .iter()
        .filter(|message| !receipted.is_some_and(|receipted| receipted.contains(message.id())));
    for message in new_messages {
        transaction.prepare_cached(
            "INSERT OR IGNORE INTO message_receipts (session_id, submission_id) VALUES (?1, ?2)")?.execute(
            params![checkpoint.session_id, message.id()],
        )?;
    }
    if let Some(transcript_json) = serialized.transcript {
        transaction
            .prepare_cached(
                "INSERT INTO transcript_delta (session_id, sequence, items_json)
             VALUES (?1, ?2, ?3)",
            )?
            .execute(params![checkpoint.session_id, sequence, transcript_json])?;
    }
    if let Some((started_at_ms, record_json)) = serialized.execution {
        transaction
            .prepare_cached(
                "INSERT INTO execution_journal (
                 session_id, sequence, record_json, started_at_ms
             ) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                checkpoint.session_id,
                sequence,
                record_json,
                started_at_ms,
            ])?;
    }
    Ok(())
}

/// The `sessions` columns `session_summary_row` decodes, in its order.
const SESSION_COLUMNS: &str = "session_id, parent_session_id, parent_sequence, latest_sequence,
    catalog_visible, first_user_message, session_context_json, execution_stats_json,
    created_at, updated_at";

fn load_session_summary(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<SessionSummary>> {
    connection
        .prepare_cached(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE session_id = ?1"
        ))?
        .query([session_id])?
        .next()?
        .map(session_summary_row)
        .transpose()
}

fn session_summary_row(row: &rusqlite::Row<'_>) -> Result<SessionSummary> {
    let session_context: SessionContext = serde_json::from_str(&row.get::<_, String>(6)?)?;
    validate_session_context(&session_context)?;
    let execution_stats: ExecutionStats = serde_json::from_str(&row.get::<_, String>(7)?)?;
    let parent_sequence: Option<i64> = row.get(2)?;
    let sequence: i64 = row.get(3)?;
    Ok(SessionSummary {
        session_id: row.get(0)?,
        session_context,
        parent_session_id: row.get(1)?,
        parent_sequence: parent_sequence
            .map(u64::try_from)
            .transpose()
            .map_err(|error| {
                Error::Checkpoint(format!("session has a negative parent sequence: {error}"))
            })?,
        sequence: u64::try_from(sequence).map_err(|error| {
            Error::Checkpoint(format!("session has a negative sequence: {error}"))
        })?,
        catalog_visible: row.get(4)?,
        first_user_message: row.get(5)?,
        execution_stats,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

/// Fetch one extra row to determine whether a subsequent page exists.
fn page_limit(name: &str, limit: usize) -> Result<i64> {
    if limit == 0 {
        return Err(Error::Checkpoint(format!(
            "{name} page limit must be positive"
        )));
    }
    limit
        .checked_add(1)
        .and_then(|limit| i64::try_from(limit).ok())
        .ok_or_else(|| Error::Checkpoint(format!("{name} page limit is too large")))
}

fn page_bounds(name: &str, limit: usize, before_sequence: Option<u64>) -> Result<(i64, i64)> {
    let limit = page_limit(name, limit)?;
    // An inclusive bound lets SQLite seek on (session_id, sequence), including the first page.
    let last = match before_sequence {
        None => i64::MAX,
        Some(before) => {
            i64::try_from(before).map_err(|error| {
                Error::Checkpoint(format!("{name} cursor exceeds SQLite INTEGER: {error}"))
            })? - 1
        }
    };
    Ok((limit, last))
}

fn row_text<'a>(row: &'a rusqlite::Row<'_>, column: usize) -> Result<&'a str> {
    Ok(row
        .get_ref(column)?
        .as_str()
        .map_err(rusqlite::Error::from)?)
}

fn row_sequence(row: &rusqlite::Row<'_>, name: &str) -> Result<u64> {
    u64::try_from(row.get::<_, i64>(0)?)
        .map_err(|error| Error::Checkpoint(format!("{name} row has a negative sequence: {error}")))
}

fn sequence_page<T>(
    mut rows: rusqlite::Rows<'_>,
    limit: usize,
    name: &str,
    mut decode: impl FnMut(&rusqlite::Row<'_>, u64) -> Result<T>,
) -> Result<(Vec<T>, Option<u64>)> {
    let mut items = Vec::new();
    let mut last = None;
    while let Some(row) = rows.next()? {
        if items.len() == limit {
            return Ok((items, last));
        }
        let sequence = row_sequence(row, name)?;
        items.push(decode(row, sequence)?);
        last = Some(sequence);
    }
    Ok((items, None))
}

fn session_cursor(session: &SessionSummary) -> SessionCursor {
    SessionCursor {
        updated_at: session.updated_at,
        sequence: session.sequence,
        session_id: session.session_id.share(),
    }
}

fn decode_checkpoint(session_id: &SessionId, sequence: i64, json: &str) -> Result<Checkpoint> {
    let checkpoint = serde_json::from_str::<DecodedHeader>(json)?.into_checkpoint()?;
    let sequence = u64::try_from(sequence).map_err(|error| {
        Error::Checkpoint(format!("checkpoint row has a negative sequence: {error}"))
    })?;
    checkpoint.validate()?;
    if &checkpoint.session_id != session_id || checkpoint.sequence != sequence {
        return Err(Error::Checkpoint(
            "checkpoint row does not match its index".into(),
        ));
    }
    Ok(checkpoint)
}

fn decode_execution(json: &str) -> Result<ExecutionRecord> {
    let execution: ExecutionRecord = serde_json::from_str(json)?;
    validate_execution_record(&execution)?;
    Ok(execution)
}

fn validate_execution(checkpoint: &Checkpoint, execution: &ExecutionRecord) -> Result<()> {
    if checkpoint.active_execution.is_some() {
        return Err(Error::Checkpoint(
            "a terminal execution requires an idle checkpoint".into(),
        ));
    }
    if execution.session_id != checkpoint.session_id {
        return Err(Error::Checkpoint(
            "execution record does not match its checkpoint".into(),
        ));
    }
    validate_execution_record(execution)
}

fn validate_execution_record(execution: &ExecutionRecord) -> Result<()> {
    crate::protocol::validate_message_content(&execution.author, "execution origin", &[])?;
    if execution.submission_id.trim().is_empty() || execution.turn_id.trim().is_empty() {
        return Err(Error::Checkpoint(
            "execution record identifiers cannot be empty".into(),
        ));
    }
    if execution.started_at_ms < 0 || execution.finished_at_ms < execution.started_at_ms {
        return Err(Error::Checkpoint(
            "execution record has invalid timestamps".into(),
        ));
    }
    let elapsed_ms =
        u64::try_from(execution.finished_at_ms - execution.started_at_ms).map_err(|error| {
            Error::Checkpoint(format!("execution elapsed time is unsupported: {error}"))
        })?;
    if execution.elapsed_ms != elapsed_ms {
        return Err(Error::Checkpoint(
            "execution elapsed time does not match its timestamps".into(),
        ));
    }
    if execution.failed_tool_calls > execution.tool_calls {
        return Err(Error::Checkpoint(
            "execution failed-tool count exceeds tool count".into(),
        ));
    }
    Ok(())
}

fn prepare_path(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    {
        crate::owner_only::open(path)?;
    }
    Ok(())
}

fn decode_journal_event(
    connection: &Connection,
    session_id: &SessionId,
    row: &rusqlite::Row<'_>,
    sequence: u64,
) -> Result<JournalEvent> {
    Ok(JournalEvent {
        sequence,
        recorded_at_ms: row.get(1)?,
        event: event_journal::decode_event(connection, session_id, row_text(row, 2)?)?,
        stream_metrics: serde_json::from_str(row_text(row, 3)?)?,
    })
}

#[cfg(test)]
mod tests;
