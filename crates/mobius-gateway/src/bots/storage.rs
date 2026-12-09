use mobius::SessionId;
use mobius::backend::checkpoint::sqlite::SqliteFormat;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::wire::{RoutineRun, RoutineRunStatus};
use crate::{Error, Result};

pub(crate) const STATE_FILE: &str = "bots.sqlite3";

pub(crate) const BOT_DATABASE: SqliteFormat = SqliteFormat::new(*b"MBBT");
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS catalog (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    state_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS routine_runs (
    ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    routine_id TEXT NOT NULL,
    bot_id TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    status TEXT NOT NULL CHECK (
        status IN ('running', 'succeeded', 'failed', 'skipped', 'cancelled')
    ),
    session_id TEXT,
    message TEXT,
    failure TEXT,
    CHECK ((status = 'running') = (finished_at IS NULL)),
    CHECK (status != 'running' OR session_id IS NOT NULL)
);
CREATE INDEX IF NOT EXISTS routine_runs_routine_recent
    ON routine_runs(routine_id, ordinal DESC);
CREATE INDEX IF NOT EXISTS routine_runs_bot_recent
    ON routine_runs(bot_id, ordinal DESC);
CREATE INDEX IF NOT EXISTS routine_runs_active
    ON routine_runs(routine_id) WHERE status = 'running';
CREATE TABLE IF NOT EXISTS hook_bindings (
    bot_id TEXT NOT NULL,
    id TEXT NOT NULL,
    routine_id TEXT,
    selector_json TEXT NOT NULL,
    action_json TEXT NOT NULL,
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    after_sequence INTEGER NOT NULL CHECK (after_sequence >= 0),
    starts_at INTEGER NOT NULL,
    PRIMARY KEY (bot_id, id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS hook_events (
    id TEXT PRIMARY KEY,
    bot_id TEXT NOT NULL,
    source_json TEXT NOT NULL,
    occurred_at INTEGER NOT NULL,
    event_json TEXT NOT NULL
    , published INTEGER NOT NULL DEFAULT 0 CHECK (published IN (0, 1))
);
CREATE TABLE IF NOT EXISTS hook_outbox (
    id TEXT PRIMARY KEY,
    event_id TEXT NOT NULL REFERENCES hook_events(id) ON DELETE CASCADE,
    binding_id TEXT NOT NULL,
    bot_id TEXT NOT NULL,
    action_json TEXT NOT NULL,
    retry_at INTEGER,
    accepted INTEGER NOT NULL DEFAULT 0 CHECK (accepted IN (0, 1)),
    last_error TEXT
);
CREATE INDEX IF NOT EXISTS hook_bindings_routine ON hook_bindings(routine_id) WHERE routine_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS hook_delivery_history ON hook_outbox(bot_id,binding_id);
CREATE INDEX IF NOT EXISTS hook_outbox_due ON hook_outbox(retry_at) WHERE accepted = 0;
CREATE INDEX IF NOT EXISTS hook_events_unpublished
    ON hook_events(occurred_at) WHERE published = 0;
CREATE INDEX IF NOT EXISTS hook_outbox_event
    ON hook_outbox(event_id);
CREATE TABLE IF NOT EXISTS routine_commands (
    command_id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES routine_runs(id) ON DELETE CASCADE,
    cause_json TEXT
);
CREATE TABLE IF NOT EXISTS routine_stop_requests (
    run_id TEXT PRIMARY KEY REFERENCES routine_runs(id) ON DELETE CASCADE,
    command_id TEXT NOT NULL UNIQUE,
    cause_json TEXT
);
CREATE TABLE IF NOT EXISTS bot_session_cursors (
    session_id TEXT PRIMARY KEY,
    bot_id TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK (sequence >= 0)
);
";

// Optional integrations create their own metadata without changing the existing catalog.
const OPTIONAL_SCHEMA: &str = "
CREATE INDEX IF NOT EXISTS pending_watch_actions ON hook_outbox(bot_id,binding_id) WHERE accepted=0 AND retry_at IS NOT NULL;
CREATE TABLE IF NOT EXISTS watch_setups (
    id TEXT PRIMARY KEY, bot_id TEXT NOT NULL, name TEXT NOT NULL,
    digest BLOB CHECK(length(digest)=32), expires_at INTEGER NOT NULL, received_at INTEGER
);
CREATE INDEX IF NOT EXISTS watch_setups_name ON watch_setups(bot_id,name);
CREATE TABLE IF NOT EXISTS watch_setup_receipts (
    event_id TEXT PRIMARY KEY,
    payload_digest BLOB NOT NULL CHECK(length(payload_digest)=32),
    setup_id TEXT REFERENCES watch_setups(id) ON DELETE CASCADE,
    bot_id TEXT,
    binding_id TEXT,
    CHECK ((setup_id IS NULL) = (bot_id IS NOT NULL AND binding_id IS NOT NULL)),
    FOREIGN KEY (bot_id,binding_id) REFERENCES hook_bindings(bot_id,id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS watch_setup_receipts_setup ON watch_setup_receipts(setup_id);
CREATE TABLE IF NOT EXISTS watch_credentials (
    routine_id TEXT PRIMARY KEY,
    bot_id TEXT NOT NULL,
    binding_id TEXT NOT NULL,
    digest BLOB NOT NULL CHECK(length(digest)=32),
    window_start INTEGER NOT NULL DEFAULT 0,
    window_count INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY (bot_id,binding_id) REFERENCES hook_bindings(bot_id,id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS disconnected_watches (
    routine_id TEXT PRIMARY KEY REFERENCES watch_credentials(routine_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS watch_event_digests (
    event_id TEXT PRIMARY KEY REFERENCES hook_events(id) ON DELETE CASCADE,
    payload_digest BLOB NOT NULL CHECK(length(payload_digest)=32)
);
CREATE TABLE IF NOT EXISTS watch_profiles (
    id TEXT PRIMARY KEY, revision TEXT NOT NULL, config TEXT NOT NULL, signing_key TEXT
);
CREATE TABLE IF NOT EXISTS watch_setup_owners (
    id TEXT PRIMARY KEY REFERENCES watch_setups(id) ON DELETE CASCADE, client_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS watch_samples (
    id TEXT PRIMARY KEY REFERENCES watch_setups(id) ON DELETE CASCADE, sample TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS watch_deliveries (
    id INTEGER PRIMARY KEY, routine_id TEXT NOT NULL REFERENCES watch_credentials(routine_id) ON DELETE CASCADE,
    received_at INTEGER NOT NULL, status TEXT NOT NULL, http_status INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS watch_recent ON watch_deliveries(routine_id,id DESC);
CREATE TRIGGER IF NOT EXISTS forget_watch_profile AFTER DELETE ON watch_credentials BEGIN
    DELETE FROM watch_profiles WHERE id=OLD.routine_id;
END;
CREATE TRIGGER IF NOT EXISTS forget_watch_draft AFTER DELETE ON watch_setups
WHEN NOT EXISTS (SELECT 1 FROM watch_credentials WHERE routine_id=OLD.id) BEGIN
    DELETE FROM watch_profiles WHERE id=OLD.id;
END;
CREATE TRIGGER IF NOT EXISTS revoke_ineligible_receiver AFTER UPDATE ON hook_bindings
WHEN NEW.routine_id IS NOT NULL AND (
    json_extract(NEW.selector_json,'$.kind') IS NOT 'custom_received' OR
    json_extract(NEW.selector_json,'$.source.bot_id') IS NOT NEW.bot_id OR
    json_type(NEW.selector_json,'$.custom_name') IS NOT 'text' OR
    json_extract(NEW.action_json,'$.command.action.type') IS NOT 'start'
) BEGIN DELETE FROM watch_credentials WHERE routine_id=NEW.routine_id AND binding_id=NEW.id; END;
CREATE TABLE IF NOT EXISTS telemetry_cursors (
    sink_id TEXT PRIMARY KEY,
    after_rowid INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS hook_journal_sequences (
    event_id TEXT PRIMARY KEY REFERENCES hook_events(id) ON DELETE CASCADE,
    sequence INTEGER NOT NULL CHECK (sequence > 0)
);
CREATE TABLE IF NOT EXISTS routine_policies (
    routine_id TEXT PRIMARY KEY,
    bot_id TEXT NOT NULL,
    policy_json TEXT NOT NULL,
    recipe_id TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS routine_policies_bot_recipe
    ON routine_policies(bot_id, recipe_id) WHERE recipe_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS routine_run_policies (
    run_id TEXT PRIMARY KEY REFERENCES routine_runs(id) ON DELETE CASCADE,
    routine_id TEXT NOT NULL,
    bot_id TEXT NOT NULL,
    session_id TEXT NOT NULL UNIQUE,
    policy_json TEXT NOT NULL,
    recipe_id TEXT,
    persistent_session_id TEXT NOT NULL,
    baseline_chat_sequence INTEGER NOT NULL CHECK (baseline_chat_sequence >= 0)
);
CREATE TABLE IF NOT EXISTS routine_staged_results (
    run_id TEXT PRIMARY KEY REFERENCES routine_runs(id) ON DELETE CASCADE,
    turn_id TEXT NOT NULL,
    outcome_json TEXT NOT NULL,
    staged_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS routine_run_outcomes (
    run_id TEXT PRIMARY KEY REFERENCES routine_runs(id) ON DELETE CASCADE,
    outcome_json TEXT NOT NULL,
    committed_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS routine_findings (
    scope_key TEXT NOT NULL,
    finding_key TEXT NOT NULL,
    finding_version TEXT NOT NULL,
    run_id TEXT NOT NULL,
    committed_at INTEGER NOT NULL,
    PRIMARY KEY (scope_key, finding_key, finding_version)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS routine_findings_run ON routine_findings(run_id);
CREATE TABLE IF NOT EXISTS routine_notifications (
    delivery_id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL UNIQUE REFERENCES routine_runs(id) ON DELETE CASCADE,
    routine_id TEXT NOT NULL,
    bot_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    baseline_chat_sequence INTEGER NOT NULL CHECK (baseline_chat_sequence >= 0),
    text TEXT NOT NULL,
    evidence_json TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'delivered', 'failed')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    retry_at INTEGER,
    receipt_sequence INTEGER,
    last_error TEXT
);
CREATE INDEX IF NOT EXISTS routine_notifications_due
    ON routine_notifications(retry_at) WHERE status = 'pending' AND retry_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS routine_notifications_routine
    ON routine_notifications(routine_id, updated_at DESC);
";

pub(crate) struct BotStorage {
    pub(super) connection: Mutex<Connection>,
    pub(crate) samples: tokio::sync::broadcast::Sender<Arc<crate::wire::WatchSample>>,
    catalog_generation: AtomicU64,
    telemetry_notify: OnceLock<(Weak<tokio::sync::Notify>, Weak<crate::host::WorkActivity>)>,
}

impl BotStorage {
    pub(super) fn open(path: &Path) -> Result<(Self, bool)> {
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        let initialized = BOT_DATABASE.initialized(&connection)?;
        protect_database_files(path)?;
        let journal_mode: String =
            connection.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(Error::Internal(format!(
                "SQLite could not enable Bot storage WAL mode: {journal_mode}"
            )));
        }
        configure_connection(&connection)?;
        if !initialized {
            BOT_DATABASE.initialize(&mut connection, SCHEMA)?;
        }
        connection.execute_batch(OPTIONAL_SCHEMA)?;
        // SQLite creates the WAL and shared-memory files with the database file's mode.
        protect_database_files(path)?;
        let persisted = connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM catalog WHERE id = 1)",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        Ok((
            Self {
                connection: Mutex::new(connection),
                samples: tokio::sync::broadcast::Sender::new(64),
                catalog_generation: AtomicU64::new(0),
                telemetry_notify: OnceLock::new(),
            },
            persisted,
        ))
    }

    pub(super) fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(crate::poisoned("Bot storage"))
    }

    pub(super) fn load_catalog(&self) -> Result<Option<String>> {
        read_catalog(&*self.lock()?)
    }

    pub(crate) fn attach_telemetry_notify(
        &self,
        notify: &Arc<tokio::sync::Notify>,
        activity: &Arc<crate::host::WorkActivity>,
    ) {
        if self
            .telemetry_notify
            .set((Arc::downgrade(notify), Arc::downgrade(activity)))
            .is_err()
        {
            tracing::debug!("Bot telemetry notification is already attached");
        }
    }

    pub(super) fn catalog_generation(&self) -> u64 {
        self.catalog_generation.load(Ordering::Acquire)
    }

    pub(super) fn bump_catalog_generation(&self) {
        self.catalog_generation.fetch_add(1, Ordering::Release);
    }

    /// The catalog with the stamp it was read at, unless nothing committed since `stamp`.
    pub(super) fn catalog_since(
        &self,
        stamp: Option<CatalogStamp>,
    ) -> Result<Option<(CatalogStamp, Option<String>)>> {
        let connection = self.lock()?;
        // data_version moves on commits by other connections; catalog_generation moves on our catalog writes.
        let current = CatalogStamp {
            data_version: connection.query_row("PRAGMA data_version", [], |row| row.get(0))?,
            catalog_generation: self.catalog_generation(),
        };
        if stamp == Some(current) {
            return Ok(None);
        }
        let catalog = read_catalog(&connection)?;
        drop(connection);
        Ok(Some((current, catalog)))
    }

    pub(super) fn save_catalog(&self, state_json: &str) -> Result<()> {
        self.transaction(|transaction| save_catalog_row(transaction, state_json))?;
        self.bump_catalog_generation();
        Ok(())
    }

    pub(super) fn delete_runs_and_save_catalog(
        &self,
        state_json: &str,
        routine_id: Option<&str>,
        bot_id: Option<&str>,
        event: Option<&crate::wire::HookEvent>,
        accepted_action_id: Option<&str>,
    ) -> Result<()> {
        debug_assert!(routine_id.is_some() ^ bot_id.is_some());
        self.transaction(|transaction| {
            super::events::accept_action(transaction, accepted_action_id)?;
            if let Some(routine_id) = routine_id {
                super::completion::delete_routine_completion_in_tx(transaction, routine_id)?;
                transaction
                    .execute(
                        "DELETE FROM routine_runs WHERE routine_id = ?1",
                        [routine_id],
                    )?;
            } else if let Some(bot_id) = bot_id {
                super::completion::delete_bot_completion_in_tx(transaction, bot_id)?;
                transaction
                    .execute("DELETE FROM routine_runs WHERE bot_id = ?1", [bot_id])?;
            }
            if let Some(routine_id) = routine_id {
                let source = serde_json::to_string(&crate::wire::HookSource::Routine {
                    routine_id: routine_id.into(),
                })?;
                transaction.execute(
                    "DELETE FROM hook_bindings WHERE routine_id = ?1",
                    [routine_id],
                )?;
                transaction.execute("DELETE FROM hook_outbox WHERE accepted=0 AND event_id IN(SELECT id FROM hook_events WHERE source_json=?1)", [&source])?;
            } else if let Some(bot_id) = bot_id {
                for table in [
                    "hook_bindings",
                    "hook_events",
                    "bot_session_cursors",
                    "watch_setups",
                ] {
                    transaction
                        .execute(&format!("DELETE FROM {table} WHERE bot_id = ?1"), [bot_id])?;
                }
            }
            save_catalog_row(transaction, state_json)?;
            if let Some(event) = event {super::events::record_event(transaction,event,None)?;}
            Ok(())
        })?;
        self.bump_catalog_generation();
        Ok(())
    }

    pub(super) fn command_run(&self, command_id: &str) -> Result<Option<RoutineRun>> {
        let connection = self.lock()?;
        let run_id = connection
            .query_row(
                "SELECT run_id FROM routine_commands WHERE command_id = ?1",
                [command_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let run = run_id
            .map(|id| {
                query_run(&connection, &id)?
                    .ok_or_else(|| Error::Internal("routine command receipt has no run".into()))
            })
            .transpose();
        drop(connection);
        run
    }

    pub(super) fn insert_run_with_cause(
        &self,
        run: &RoutineRun,
        command_id: &str,
        cause: Option<&crate::wire::HookEvent>,
        baseline_chat_sequence: u64,
    ) -> Result<()> {
        self.transaction(|transaction| {
            insert_run_row(transaction, run)?;
            super::completion::snapshot_run_policy_in_tx(transaction, run, baseline_chat_sequence)?;
            transaction.execute(
                "INSERT INTO routine_commands(command_id,run_id,cause_json) VALUES(?1,?2,?3)",
                params![
                    command_id,
                    run.id,
                    cause.map(serde_json::to_string).transpose()?
                ],
            )?;
            if cause.is_some() {
                super::events::accept_action(transaction, Some(command_id))?;
            }
            super::events::record_run(transaction, run)
        })
    }

    pub(crate) fn request_run_stop(
        &self,
        run_id: &str,
        command_id: &str,
        cause: Option<&crate::wire::HookEvent>,
    ) -> Result<()> {
        self.transaction(|transaction| {
            if let Some(previous) = transaction.query_row("SELECT run_id FROM routine_stop_requests WHERE command_id = ?1", [command_id], |row| row.get::<_,String>(0)).optional()? {
                if previous != run_id {return Err(Error::Internal("stop command identity targets another run".into()));}
                return Ok(());
            }
            let run = query_run(transaction, run_id)?.ok_or_else(||Error::Invalid("unknown routine run".into()))?;
            if run.status != RoutineRunStatus::Running {return Err(Error::Invalid("only an active invocation can be stopped".into()));}
            transaction.execute("INSERT INTO routine_stop_requests(run_id,command_id,cause_json) VALUES(?1,?2,?3) ON CONFLICT(run_id) DO NOTHING",params![run_id,command_id,cause.map(serde_json::to_string).transpose()?])?;
            Ok(())
        })
    }

    pub(crate) fn run_cancel_requested(&self, run_id: &str) -> Result<bool> {
        let connection = self.lock()?;
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM routine_stop_requests WHERE run_id=?1)",
            [run_id],
            |row| row.get(0),
        )?)
    }

    pub(super) fn has_running(&self, routine_id: &str) -> Result<bool> {
        let connection = self.lock()?;
        Ok(connection.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM routine_runs
                 WHERE routine_id = ?1 AND status = 'running'
             )",
            [routine_id],
            |row| row.get::<_, bool>(0),
        )?)
    }

    pub(crate) fn running_routine_count(&self) -> Result<u64> {
        let connection = self.lock()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM routine_runs WHERE status='running'",
            [],
            |row| row.get(0),
        )?;
        drop(connection);
        u64::try_from(count)
            .map_err(|error| Error::Internal(format!("invalid routine count: {error}")))
    }

    pub(crate) fn has_running_routines(&self) -> Result<bool> {
        let connection = self.lock()?;
        Ok(connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM routine_runs WHERE status = 'running')",
            [],
            |row| row.get::<_, bool>(0),
        )?)
    }

    pub(super) fn validate_run_owners(&self, bot_ids: &BTreeSet<&str>) -> Result<()> {
        let connection = self.lock()?;
        let mut statement = connection.prepare("SELECT DISTINCT bot_id FROM routine_runs")?;
        let owners = statement.query_map([], |row| row.get::<_, String>(0))?;
        let first_failure = owners
            .map(|bot_id| bot_id.map(|bot_id| bot_ids.contains(bot_id.as_str())))
            .find(|owned| !matches!(owned, Ok(true)));
        drop(statement);
        drop(connection);
        match first_failure {
            None => Ok(()),
            Some(Ok(_)) => Err(Error::Internal("persisted routine run has no Bot".into())),
            Some(Err(error)) => Err(error.into()),
        }
    }

    pub(super) fn history_routine_candidates(&self, prefix: &str) -> Result<Vec<String>> {
        let connection = self.lock()?;
        // Two distinct IDs suffice to reject an ambiguous prefix. Seek the index
        // and stop at the first nonmatch rather than scanning unrelated history.
        let mut statement = connection.prepare(
            "SELECT DISTINCT routine_id FROM routine_runs
             WHERE routine_id >= ?1 ORDER BY routine_id LIMIT 2",
        )?;
        let mut rows = statement.query([prefix])?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            if !id.starts_with(prefix) {
                break;
            }
            let exact = id == prefix;
            ids.push(id);
            if exact {
                break;
            }
        }
        drop(rows);
        drop(statement);
        drop(connection);
        Ok(ids)
    }

    #[cfg(test)]
    pub(crate) fn finish_run(
        &self,
        id: &str,
        status: RoutineRunStatus,
        finished_at: i64,
        message: Option<Arc<str>>,
        failure: Option<mobius::FailureClass>,
    ) -> Result<RoutineRun> {
        self.finish_run_with_completion(id, status, finished_at, message, failure, true, 0)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "completion finalization atomically consumes status, failure, authority, and chat watermark"
    )]
    pub(crate) fn finish_run_with_completion(
        &self,
        id: &str,
        status: RoutineRunStatus,
        finished_at: i64,
        message: Option<Arc<str>>,
        failure: Option<mobius::FailureClass>,
        routine_enabled: bool,
        latest_user_sequence: u64,
    ) -> Result<RoutineRun> {
        self.transaction(|transaction| {
            let mut run = query_run(transaction, id)?
                .ok_or_else(|| Error::Invalid(format!("unknown routine run `{id}`")))?;
            if status == RoutineRunStatus::Running {
                return Err(Error::Internal(
                    "cannot finish a run with running status".into(),
                ));
            }
            if run.status != RoutineRunStatus::Running {
                if run.status == status && run.message == message {
                    return Ok(run);
                }
                return Err(Error::Internal(
                    "routine run already has a different terminal result".into(),
                ));
            }
            run.status = status;
            run.finished_at = Some(finished_at);
            run.message = message;
            run.failure = failure;
            super::completion::finalize_run_completion_in_tx(
                transaction,
                &mut run,
                routine_enabled,
                latest_user_sequence,
                finished_at,
            )?;
            validate_run(&run)?;
            transaction.execute(
                "UPDATE routine_runs SET finished_at = ?1, status = ?2, message = ?3, failure = ?4 WHERE id = ?5 AND status = 'running'",
                params![
                    finished_at,
                    status_text(run.status),
                    run.message,
                    run.failure.map(failure_text),
                    id
                ],
            )?;
            super::events::record_run(transaction, &run)?;
            Ok(run)
        })
    }

    pub(super) fn history(&self, routine_id: Option<&str>) -> Result<Vec<RoutineRun>> {
        let connection = self.lock()?;
        let filter = if routine_id.is_some() {
            "WHERE r.routine_id = ?1"
        } else {
            ""
        };
        let mut statement =
            connection.prepare(&format!("{RUN_SELECT} {filter} ORDER BY r.ordinal DESC"))?;
        let runs = statement
            .query_map(rusqlite::params_from_iter(routine_id), run_from_row)?
            .map(|run| {
                let run = run?;
                validate_run(&run)?;
                Ok(run)
            })
            .collect();
        drop(statement);
        drop(connection);
        runs
    }

    pub(super) fn session_ids_for_routine(&self, routine_id: &str) -> Result<Vec<SessionId>> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT session_id FROM routine_runs
                 WHERE routine_id = ?1 AND session_id IS NOT NULL",
        )?;
        let session_ids: rusqlite::Result<Vec<SessionId>> = statement
            .query_map([routine_id], |row| row.get(0))?
            .collect();
        drop(statement);
        drop(connection);
        Ok(session_ids?)
    }

    pub(super) fn run(&self, id: &str) -> Result<RoutineRun> {
        let connection = self.lock()?;
        query_run(&connection, id)?
            .ok_or_else(|| Error::Invalid(format!("unknown routine run `{id}`")))
            .and_then(|run| validate_run(&run).map(|()| run))
    }

    pub(super) fn delete_run(&self, id: &str) -> Result<RoutineRun> {
        self.transaction(|transaction| {
            let run = query_run(transaction, id)?
                .ok_or_else(|| Error::Invalid(format!("unknown routine run `{id}`")))?;
            if run.status == RoutineRunStatus::Running {
                return Err(Error::Invalid(format!(
                    "routine run {id} is currently running"
                )));
            }
            transaction.execute("DELETE FROM routine_runs WHERE id = ?1", [id])?;
            Ok(run)
        })
    }

    pub(super) fn transaction<T>(
        &self,
        operation: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = operation(&transaction)?;
        transaction.commit()?;
        drop(connection);
        if let Some((notify, activity)) = self.telemetry_notify.get() {
            if let Some(activity) = activity.upgrade() {
                activity.wake();
            }
            if let Some(notify) = notify.upgrade() {
                notify.notify_one();
            }
        }
        Ok(result)
    }
}

/// When the Bot database was last read: every commit changes one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CatalogStamp {
    data_version: i64,
    catalog_generation: u64,
}

fn read_catalog(connection: &Connection) -> Result<Option<String>> {
    connection
        .query_row("SELECT state_json FROM catalog WHERE id = 1", [], |row| {
            let catalog = row.get_ref(0)?.as_str()?;
            Ok(
                if u64::try_from(catalog.len()).unwrap_or(u64::MAX) > super::MAX_STATE_BYTES {
                    Err(Error::Internal("Bot state is too large".into()))
                } else {
                    Ok(catalog.to_owned())
                },
            )
        })
        .optional()?
        .transpose()
}

fn configure_connection(connection: &Connection) -> Result<()> {
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(())
}

fn protect_database_files(path: &Path) -> Result<()> {
    {
        if let Some(parent) = path.parent() {
            fs::set_permissions(parent, mobius::owner_only::dir())?;
        }
        for candidate in [
            path.to_owned(),
            PathBuf::from(format!("{}-wal", path.display())),
            PathBuf::from(format!("{}-shm", path.display())),
        ] {
            if candidate.exists() {
                fs::set_permissions(candidate, mobius::owner_only::file())?;
            }
        }
    }
    Ok(())
}

pub(super) fn save_catalog_row(
    transaction: &rusqlite::Transaction<'_>,
    state_json: &str,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO catalog (id, state_json) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET state_json = excluded.state_json",
        [state_json],
    )?;
    Ok(())
}

fn insert_run_row(transaction: &rusqlite::Transaction<'_>, run: &RoutineRun) -> Result<()> {
    transaction.execute(
        "INSERT INTO routine_runs (
                 id, routine_id, bot_id, started_at, finished_at, status, session_id, message
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run.id,
            run.routine_id,
            run.bot_id,
            run.started_at,
            run.finished_at,
            status_text(run.status),
            run.session_id,
            run.message,
        ],
    )?;
    Ok(())
}

const RUN_SELECT: &str =
    "SELECT r.id, r.routine_id, r.bot_id, r.started_at, r.finished_at, r.status,
    r.session_id, r.message, r.failure,
    o.outcome_json,
    n.delivery_id, n.session_id, n.status, n.updated_at, n.receipt_sequence, n.last_error
    FROM routine_runs AS r
    LEFT JOIN routine_run_outcomes AS o ON o.run_id = r.id
    LEFT JOIN routine_notifications AS n ON n.run_id = r.id";

fn query_run(source: &Connection, id: &str) -> Result<Option<RoutineRun>> {
    Ok(source
        .query_row(&format!("{RUN_SELECT} WHERE r.id = ?1"), [id], run_from_row)
        .optional()?)
}

fn run_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RoutineRun> {
    let status: String = row.get(5)?;
    let status = match status.as_str() {
        "running" => RoutineRunStatus::Running,
        "succeeded" => RoutineRunStatus::Succeeded,
        "failed" => RoutineRunStatus::Failed,
        "skipped" => RoutineRunStatus::Skipped,
        "cancelled" => RoutineRunStatus::Cancelled,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let outcome = row
        .get::<_, Option<String>>(9)?
        .map(|text| serde_json::from_str(&text))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, error.into())
        })?;
    let delivery = row
        .get::<_, Option<Arc<str>>>(10)?
        .map(
            |delivery_id| -> rusqlite::Result<crate::wire::RoutineNotificationDelivery> {
                let status_text: String = row.get(12)?;
                let status = super::completion::delivery_status_from_str(&status_text)?;
                let receipt_sequence = row
                    .get::<_, Option<i64>>(14)?
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            14,
                            rusqlite::types::Type::Integer,
                            error.into(),
                        )
                    })?;
                Ok(crate::wire::RoutineNotificationDelivery {
                    delivery_id,
                    session_id: row.get(11)?,
                    status,
                    at: row.get(13)?,
                    receipt_sequence,
                    error: row.get(15)?,
                })
            },
        )
        .transpose()?
        .map(Box::new);
    Ok(RoutineRun {
        id: row.get(0)?,
        routine_id: row.get(1)?,
        bot_id: row.get(2)?,
        started_at: row.get(3)?,
        finished_at: row.get(4)?,
        status,
        session_id: row.get(6)?,
        message: row.get(7)?,
        failure: row
            .get::<_, Option<String>>(8)?
            .map(|text| serde_json::from_value(serde_json::Value::String(text)))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    8,
                    rusqlite::types::Type::Text,
                    error.into(),
                )
            })?,
        outcome,
        delivery,
    })
}

fn failure_text(failure: mobius::FailureClass) -> String {
    match serde_json::to_value(failure) {
        Ok(serde_json::Value::String(text)) => text,
        _ => String::new(),
    }
}

fn validate_run(run: &RoutineRun) -> Result<()> {
    if uuid::Uuid::parse_str(&run.id).is_err() {
        return Err(Error::Internal("invalid persisted routine run ID".into()));
    }
    if run.routine_id.is_empty() || run.bot_id.is_empty() {
        return Err(Error::Internal(
            "persisted routine run has an empty owner ID".into(),
        ));
    }
    // The table's CHECK constraints already tie status, finish time, and session.
    Ok(())
}

pub(super) const fn status_text(status: RoutineRunStatus) -> &'static str {
    match status {
        RoutineRunStatus::Running => "running",
        RoutineRunStatus::Succeeded => "succeeded",
        RoutineRunStatus::Failed => "failed",
        RoutineRunStatus::Skipped => "skipped",
        RoutineRunStatus::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_metadata_tables_are_available_for_existing_schema_six() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("bots.sqlite3");
        let (store, _) = BotStorage::open(&path).unwrap();
        store
            .lock()
            .unwrap()
            .execute_batch("DROP TABLE telemetry_cursors; DROP TABLE hook_journal_sequences;")
            .unwrap();
        drop(store);
        let (store, _) = BotStorage::open(&path).unwrap();
        store
            .lock()
            .unwrap()
            .execute_batch("SELECT * FROM telemetry_cursors; SELECT * FROM hook_journal_sequences;")
            .expect("schema-six stores must retain the optional metadata tables");
    }
}
