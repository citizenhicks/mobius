//! Identity and storage contract of a Mobius SQLite file.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use crate::contract::STORAGE;
use crate::{Error, Result};

/// A stable SQLite file identity. All Mobius stores share the release's storage contract.
#[derive(Debug)]
pub struct SqliteFormat {
    application_id: i32,
}

impl SqliteFormat {
    /// Declares the four-byte application ID assigned to a specific kind of database.
    #[must_use]
    pub const fn new(application_id: [u8; 4]) -> Self {
        Self {
            application_id: i32::from_be_bytes(application_id),
        }
    }

    /// Checks an existing database before starting writers for a multi-file installation.
    ///
    /// # Errors
    ///
    /// Returns an error if the path is inaccessible or its storage contract is incompatible.
    pub fn check_existing(&self, path: &Path) -> Result<()> {
        if path.try_exists()? {
            let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            self.initialized(&connection)?;
        }
        Ok(())
    }

    /// Reports whether a connection already contains this store.
    ///
    /// # Errors
    ///
    /// Rejects a foreign file, unsupported contract, or populated unmarked database.
    pub fn initialized(&self, connection: &Connection) -> Result<bool> {
        let identity: i32 =
            connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let storage: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if identity == self.application_id && storage == i64::from(STORAGE) {
            return Ok(true);
        }
        if identity == 0 && storage == 0 {
            let empty = connection.query_row(
                "SELECT NOT EXISTS (SELECT 1 FROM sqlite_schema)",
                [],
                |row| row.get(0),
            )?;
            if empty {
                return Ok(false);
            }
        }
        Err(Error::Checkpoint(format!(
            "SQLite application {identity:#010x}, storage-{storage}; expected {:#010x}, storage-{STORAGE}",
            self.application_id
        )))
    }

    /// Creates the schema and both header markers in one transaction.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be initialized or changed identity while waiting.
    pub fn initialize(&self, connection: &mut Connection, schema: &str) -> Result<()> {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !self.initialized(&transaction)? {
            transaction.execute_batch(schema)?;
            transaction.pragma_update(None, "application_id", self.application_id)?;
            transaction.pragma_update(None, "user_version", STORAGE)?;
        }
        transaction.commit()?;
        Ok(())
    }
}
