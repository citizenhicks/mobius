//! Durable typed hooks and their user-authored consumers in the Bot database.

use mobius::SessionId;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::StoredRoutine;
use super::storage::{BotStorage, save_catalog_row};
use crate::wire::{
    BotAction, BotSubscription, HookBinding, HookData, HookEvent, HookKind, HookSelector,
    HookSource, RoutineCommand, RoutineRun, RoutineRunStatus,
};
use crate::{Error, Result};

pub(crate) const MAX_HOOK_ANCESTRY: usize = 16;
pub(crate) const MAX_ROUTINE_BINDINGS: usize = 32;

#[cfg(test)]
mod tests;

pub(crate) struct PendingHookAction {
    pub(crate) bot_id: Arc<str>,
    pub(crate) id: Arc<str>,
    pub(crate) event: HookEvent,
    pub(crate) action: BotAction,
}

pub(crate) struct TelemetryEvent {
    pub(crate) rowid: i64,
    pub(crate) event: HookEvent,
    pub(crate) journal_sequence: Option<u64>,
}

impl BotStorage {
    pub(super) fn subscriptions(&self, bot_id: &str) -> Result<Vec<BotSubscription>> {
        let connection = self.lock()?;
        let mut query = connection.prepare("SELECT id, selector_json, action_json, enabled FROM hook_bindings WHERE bot_id = ?1 AND routine_id IS NULL ORDER BY id")?;
        let subscriptions = query
            .query_map([bot_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })?
            .map(|row| {
                let (id, on, action, enabled) = row?;
                Ok(BotSubscription {
                    bot_id: bot_id.into(),
                    binding: HookBinding {
                        id: id.into(),
                        on: serde_json::from_str(&on)?,
                        action: serde_json::from_str(&action)?,
                    },
                    enabled,
                })
            })
            .collect();
        drop(query);
        drop(connection);
        subscriptions
    }

    pub(crate) fn delete_subscription(&self, bot_id: &str, binding_id: &str) -> Result<()> {
        self.transaction(|tx| {
            if tx.execute(
                "DELETE FROM hook_bindings WHERE bot_id=?1 AND id=?2 AND routine_id IS NULL",
                params![bot_id, binding_id],
            )? == 0
            {
                return Err(Error::Invalid("unknown subscription".into()));
            }
            tx.execute(
                "DELETE FROM hook_outbox WHERE bot_id=?1 AND binding_id=?2 AND accepted=0",
                params![bot_id, binding_id],
            )?;
            Ok(())
        })
    }

    pub(super) fn set_subscription(
        &self,
        subscription: &BotSubscription,
        after_sequence: u64,
        now: i64,
    ) -> Result<()> {
        self.transaction(|tx| {
            save_binding(
                tx,
                &subscription.bot_id,
                None,
                &subscription.binding,
                subscription.enabled,
                after_sequence,
                now,
            )
        })
    }

    pub(super) fn save_catalog_with_hooks(
        &self,
        state_json: &str,
        routines: &[StoredRoutine],
        events: &[HookEvent],
        watch_setup_id: Option<&str>,
        now: i64,
        accepted_action_id: Option<&str>,
    ) -> Result<()> {
        self.transaction(|tx| {
            accept_action(tx, accepted_action_id)?;
            save_catalog_row(tx, state_json)?;
            for event in events {
                if let HookData::RoutineUpdated { routine_id } = &event.data {
                    tx.execute(
                        "DELETE FROM hook_outbox WHERE accepted=0 AND retry_at IS NOT NULL AND bot_id=?1 AND binding_id IN (SELECT id FROM hook_bindings WHERE bot_id=?1 AND routine_id=?2)",
                        params![event.bot_id.as_ref(), routine_id.as_ref()],
                    )?;
                }
            }
            sync_routine_bindings(tx, routines, now)?;
            if let Some(id) = watch_setup_id {
                super::watches::activate_setup(tx, id, now)?;
            }
            for event in events {
                record_event(tx, event, None, self.bot_swarm())?;
            }
            Ok(())
        })?;
        self.bump_catalog_generation();
        Ok(())
    }

    pub(crate) fn record_hook(&self, event: &HookEvent) -> Result<bool> {
        let cross_bot = self.bot_swarm();
        self.transaction(|tx| record_incoming_hook(tx, event, cross_bot))
    }

    pub(crate) fn hook_event(&self, id: &str) -> Result<Option<HookEvent>> {
        let connection = self.lock()?;
        connection
            .query_row(
                "SELECT event_json FROM hook_events WHERE id = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|json| Ok(serde_json::from_str(&json)?))
            .transpose()
    }

    pub(crate) fn unpublished_events(&self, limit: usize) -> Result<Vec<HookEvent>> {
        let connection = self.lock()?;
        let mut query = connection.prepare(
            "SELECT event_json FROM hook_events WHERE published=0 ORDER BY occurred_at,rowid LIMIT ?1",
        )?;
        let events = query
            .query_map(
                [i64::try_from(limit).map_err(|error| {
                    Error::Internal(format!("hook page is too large: {error}"))
                })?],
                |row| row.get::<_, String>(0),
            )?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect();
        drop(query);
        drop(connection);
        events
    }
    pub(crate) fn event_published(&self, id: &str) -> Result<()> {
        self.transaction(|tx| {
            tx.execute("UPDATE hook_events SET published=1 WHERE id=?1", [id])?;
            Ok(())
        })
    }

    pub(crate) fn source_cursors(&self) -> Result<std::collections::HashMap<SessionId, u64>> {
        let connection = self.lock()?;
        let mut statement =
            connection.prepare_cached("SELECT session_id, sequence FROM bot_session_cursors")?;
        let mut rows = statement.query([])?;
        let mut cursors = std::collections::HashMap::new();
        while let Some(row) = rows.next()? {
            let sequence = u64::try_from(row.get::<_, i64>(1)?)
                .map_err(|error| Error::Internal(format!("negative session cursor: {error}")))?;
            cursors.insert(row.get(0)?, sequence);
        }
        drop(rows);
        drop(statement);
        drop(connection);
        Ok(cursors)
    }

    pub(crate) fn source_cursor(&self, session_id: &SessionId) -> Result<(u64, Option<Arc<str>>)> {
        let connection = self.lock()?;
        let Some((sequence, owner)) = connection
            .query_row(
                "SELECT sequence, bot_id FROM bot_session_cursors WHERE session_id=?1",
                [session_id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            return Ok((0, None));
        };
        drop(connection);
        let sequence = u64::try_from(sequence)
            .map_err(|error| Error::Internal(format!("negative session cursor: {error}")))?;
        Ok((sequence, Some(owner.into())))
    }
    pub(crate) fn advance_source_cursor(
        &self,
        session_id: &SessionId,
        bot_id: &str,
        sequence: u64,
    ) -> Result<()> {
        self.quiet_transaction(|tx| {
            advance_cursor(tx, session_id, bot_id, sequence)?;
            Ok(())
        })
    }
    pub(crate) fn project_session(
        &self,
        session_id: &SessionId,
        event: &HookEvent,
        sequence: u64,
    ) -> Result<bool> {
        let valid_source = match &event.source {
            HookSource::Session { session_id: source } => source == session_id,
            HookSource::Bot { bot_id } => **bot_id == *event.bot_id,
            _ => false,
        };
        if !valid_source {
            return Err(Error::Internal(
                "session projection requires a matching session or owning Bot source".into(),
            ));
        }
        let cross_bot = self.bot_swarm();
        self.transaction(|tx| {
            if !advance_cursor(tx, session_id, &event.bot_id, sequence)? {
                return Ok(false);
            }
            record_event(tx, event, Some(sequence), cross_bot)
        })
    }

    pub(crate) fn pending_actions(&self, now: i64, limit: usize) -> Result<Vec<PendingHookAction>> {
        let connection = self.lock()?;
        let limit = i64::try_from(limit)
            .map_err(|error| Error::Internal(format!("hook page is too large: {error}")))?;
        let mut query=connection.prepare("SELECT outbox.id, events.event_json, outbox.action_json, outbox.bot_id FROM hook_outbox AS outbox JOIN hook_events AS events ON events.id=outbox.event_id WHERE outbox.accepted=0 AND outbox.retry_at<=?1 ORDER BY outbox.retry_at,outbox.rowid LIMIT ?2")?;
        let actions = query
            .query_map(params![now, limit], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .map(|row| {
                let (id, event, action, bot_id) = row?;
                Ok(PendingHookAction {
                    id: id.into(),
                    event: serde_json::from_str(&event)?,
                    action: serde_json::from_str(&action)?,
                    bot_id: bot_id.into(),
                })
            })
            .collect();
        drop(query);
        drop(connection);
        actions
    }

    pub(crate) fn last_delivery(
        &self,
        routine_id: &str,
    ) -> Result<Option<crate::wire::RoutineDelivery>> {
        use crate::wire::{RoutineDelivery, RoutineDeliveryStatus};
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT e.occurred_at,o.accepted,o.retry_at,o.last_error
             FROM hook_bindings b JOIN hook_outbox o ON o.bot_id=b.bot_id AND o.binding_id=b.id
             JOIN hook_events e ON e.id=o.event_id WHERE b.routine_id=?1
             AND json_extract(o.action_json,'$.command.action.type')='start'
             ORDER BY o.rowid DESC LIMIT 1",
                [routine_id],
                |row| {
                    let accepted: bool = row.get(1)?;
                    let retry: Option<i64> = row.get(2)?;
                    let status = if accepted {
                        RoutineDeliveryStatus::Delivered
                    } else if retry.is_some() {
                        RoutineDeliveryStatus::Pending
                    } else {
                        RoutineDeliveryStatus::Failed
                    };
                    Ok(RoutineDelivery {
                        at: row.get(0)?,
                        status,
                        error: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn action_accepted(&self, id: &str) -> Result<()> {
        self.transaction(|tx| {
            tx.execute(
                "UPDATE hook_outbox SET accepted=1,retry_at=NULL,last_error=NULL WHERE id=?1 AND accepted=0",
                [id],
            )?;
            Ok(())
        })
    }
    pub(crate) fn action_failed(&self, id: &str, error: &str, retry_at: Option<i64>) -> Result<()> {
        self.transaction(|tx| {
            tx.execute(
                "UPDATE hook_outbox SET last_error=?1,retry_at=?2 WHERE id=?3 AND accepted=0",
                params![error, retry_at, id],
            )?;
            Ok(())
        })
    }
    pub(crate) fn action_pending(&self, id: &str) -> Result<bool> {
        let connection = self.lock()?;
        Ok(connection.query_row("SELECT EXISTS(SELECT 1 FROM hook_outbox WHERE id=?1 AND accepted=0 AND retry_at IS NOT NULL)",[id],|row|row.get(0))?)
    }
    pub(crate) fn has_pending_deliveries(&self) -> Result<bool> {
        let connection = self.lock()?;
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM hook_outbox WHERE accepted=0 AND retry_at IS NOT NULL)",
            [],
            |row| row.get(0),
        )?)
    }
    pub(crate) fn has_enabled_event_bindings(&self) -> Result<bool> {
        let connection = self.lock()?;
        Ok(connection.query_row("SELECT EXISTS(SELECT 1 FROM hook_bindings WHERE enabled=1 AND json_extract(selector_json,'$.type')='event')",[],|row|row.get(0))?)
    }
    pub(super) fn close_session_sources(
        &self,
        events: &[HookEvent],
        state_json: &str,
        routines: &[StoredRoutine],
        removed: &[StoredRoutine],
    ) -> Result<()> {
        let cross_bot = self.bot_swarm();
        self.transaction(|tx| {
            for event in events {
                let HookSource::Session { session_id } = &event.source else {return Err(Error::Internal("closing a source requires a session event".into()));};
                if !matches!(event.data, HookData::SessionDeleted { .. } | HookData::SessionOwnerChanged { .. }) {return Err(Error::Internal("closing a source requires deletion or owner change".into()));}
                let existing = tx.query_row("SELECT event_json FROM hook_events WHERE id=?1", [&event.id], |row|row.get::<_,String>(0)).optional()?;
                if let Some(existing)=existing {
                    if existing!=serde_json::to_string(event)? {return Err(Error::Internal("closure event identity has conflicting content".into()));}
                    continue;
                }
                cancel_source_pending(tx, &event.source)?;
                tx.execute("DELETE FROM hook_outbox WHERE accepted=0 AND EXISTS(SELECT 1 FROM hook_bindings b WHERE b.bot_id=hook_outbox.bot_id AND b.id=hook_outbox.binding_id AND json_extract(b.action_json,'$.session_id')=?1)", [session_id])?;
                tx.execute("DELETE FROM hook_bindings WHERE json_extract(action_json,'$.session_id')=?1", [session_id])?;
                record_event(tx, event, None, cross_bot)?;
                tx.execute("DELETE FROM hook_bindings WHERE json_extract(selector_json,'$.source.type')='session' AND json_extract(selector_json,'$.source.session_id')=?1", [session_id])?;
                tx.execute("DELETE FROM bot_session_cursors WHERE session_id=?1", [session_id])?;
            }
            let now = chrono::Utc::now().timestamp();
            for routine in removed {
                let deleted = super::routine_event(routine, |routine_id| HookData::RoutineDeleted {routine_id}, now, None)?;
                record_event(tx, &deleted, None, cross_bot)?;
            }
            sync_routine_bindings(tx, routines, now)?;
            save_catalog_row(tx, state_json)
        })?;
        self.bump_catalog_generation();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn event_selector(source: HookSource, kind: HookKind) -> HookSelector {
    HookSelector::Event {
        source,
        kind,
        routine_outcome: None,
        session_outcome: None,
        custom_name: None,
    }
}

pub(crate) fn caused_event(
    id: Arc<str>,
    bot_id: Arc<str>,
    source: HookSource,
    data: HookData,
    now: i64,
    cause: Option<&HookEvent>,
) -> Result<HookEvent> {
    if let Some(cause) = cause {
        validate_event(cause)?;
    }
    let ancestry = cause.map_or_else(Vec::new, |cause| {
        let parent = (cause.ancestry.len() < MAX_HOOK_ANCESTRY).then_some(&cause.id);
        cause
            .ancestry
            .iter()
            .chain(parent)
            .map(Arc::clone)
            .collect()
    });
    Ok(HookEvent {
        id,
        bot_id,
        source,
        data,
        occurred_at: now,
        cause_id: cause.map(|event| Arc::clone(&event.id)),
        ancestry,
    })
}

fn cursor(connection: &Connection, session_id: &SessionId) -> Result<u64> {
    let value = connection
        .query_row(
            "SELECT sequence FROM bot_session_cursors WHERE session_id=?1",
            [session_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    u64::try_from(value)
        .map_err(|error| Error::Internal(format!("negative session cursor: {error}")))
}
fn advance_cursor(
    tx: &Transaction<'_>,
    session_id: &SessionId,
    bot_id: &str,
    sequence: u64,
) -> Result<bool> {
    if let Some(owner) = tx
        .query_row(
            "SELECT bot_id FROM bot_session_cursors WHERE session_id=?1",
            [session_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        && owner != bot_id
    {
        return Err(Error::Internal(
            "session cursor belongs to another Bot".into(),
        ));
    }
    let sequence = i64::try_from(sequence)
        .map_err(|error| Error::Internal(format!("session sequence is too large: {error}")))?;
    Ok(tx.execute("INSERT INTO bot_session_cursors(session_id,bot_id,sequence) VALUES(?1,?2,?3) ON CONFLICT(session_id) DO UPDATE SET sequence=excluded.sequence WHERE excluded.sequence>bot_session_cursors.sequence",params![session_id,bot_id,sequence])?!=0)
}
fn cancel_source_pending(tx: &Transaction<'_>, source: &HookSource) -> Result<()> {
    tx.execute("DELETE FROM hook_outbox WHERE accepted=0 AND event_id IN(SELECT id FROM hook_events WHERE source_json=?1)",[serde_json::to_string(source)?])?;
    Ok(())
}

pub(super) fn accept_action(tx: &Transaction<'_>, id: Option<&str>) -> Result<()> {
    if let Some(id) = id {
        tx.execute(
            "UPDATE hook_outbox SET accepted=1,retry_at=NULL,last_error=NULL WHERE id=?1 AND accepted=0",
            [id],
        )?;
    }
    Ok(())
}
fn save_binding(
    tx: &Transaction<'_>,
    bot_id: &str,
    routine_id: Option<&str>,
    binding: &HookBinding<BotAction>,
    enabled: bool,
    after_sequence: u64,
    now: i64,
) -> Result<()> {
    let sequence = i64::try_from(after_sequence)
        .map_err(|error| Error::Internal(format!("binding sequence is too large: {error}")))?;
    let previous = tx
        .query_row(
            "SELECT routine_id,selector_json,action_json FROM hook_bindings WHERE bot_id=?1 AND id=?2",
            params![bot_id, binding.id],
            |row| Ok((row.get::<_, Option<String>>(0)?,row.get::<_, String>(1)?,row.get::<_, String>(2)?)),
        )
        .optional()?;
    if previous
        .as_ref()
        .is_some_and(|previous| previous.0.as_deref() != routine_id)
    {
        return Err(Error::Invalid(
            "hook binding identity is already in use".into(),
        ));
    }
    let selector_json = serde_json::to_string(&binding.on)?;
    let action_json = serde_json::to_string(&binding.action)?;
    let changed = previous
        .as_ref()
        .is_some_and(|previous| previous.1 != selector_json || previous.2 != action_json);
    tx.execute("INSERT INTO hook_bindings(bot_id,id,routine_id,selector_json,action_json,enabled,after_sequence,starts_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(bot_id,id) DO UPDATE SET selector_json=excluded.selector_json,action_json=excluded.action_json,enabled=excluded.enabled,after_sequence=CASE WHEN hook_bindings.enabled=0 AND excluded.enabled=1 OR hook_bindings.selector_json!=excluded.selector_json THEN excluded.after_sequence ELSE hook_bindings.after_sequence END,starts_at=CASE WHEN hook_bindings.enabled=0 AND excluded.enabled=1 OR hook_bindings.selector_json!=excluded.selector_json THEN excluded.starts_at ELSE hook_bindings.starts_at END",params![bot_id,binding.id,routine_id,selector_json,action_json,enabled,sequence,now])?;
    if !enabled || changed {
        tx.execute(
            "DELETE FROM hook_outbox WHERE bot_id=?1 AND binding_id=?2 AND accepted=0",
            params![bot_id, binding.id],
        )?;
    }
    Ok(())
}
fn sync_routine_bindings(tx: &Transaction<'_>, routines: &[StoredRoutine], now: i64) -> Result<()> {
    let mut query =
        tx.prepare("SELECT bot_id,id,routine_id FROM hook_bindings WHERE routine_id IS NOT NULL")?;
    let held = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(query);
    for (bot_id, id, routine_id) in held {
        if !routines.iter().any(|routine| {
            *routine.id == *routine_id
                && *routine.bot_id == *bot_id
                && routine
                    .bindings
                    .iter()
                    .any(|binding| *binding.definition.id == *id)
        }) {
            // A binding ID is editable. Keep an existing receiver when exactly one
            // successor in the same routine still has the same selector and action.
            if let Some(routine) = routines
                .iter()
                .find(|r| *r.id == *routine_id && *r.bot_id == *bot_id)
            {
                let old: Option<String> = tx.query_row(
                    "SELECT b.selector_json FROM watch_credentials c JOIN hook_bindings b ON b.bot_id=c.bot_id AND b.id=c.binding_id WHERE c.routine_id=?1 AND c.binding_id=?2",
                    params![routine_id, id], |row| row.get(0)
                ).optional()?;
                if let Some(old) = old {
                    let selector: HookSelector = serde_json::from_str(&old)?;
                    let mut successors =
                        routine.bindings.iter().map(|b| &b.definition).filter(|b| {
                            b.on == selector
                                && matches!(b.action, crate::wire::RoutineAction::Start)
                        });
                    if let Some(new) = successors.next()
                        && successors.next().is_none()
                    {
                        let moved = tx.execute(
                            "INSERT INTO hook_bindings(bot_id,id,routine_id,selector_json,action_json,enabled,after_sequence,starts_at) SELECT bot_id,?3,routine_id,selector_json,action_json,enabled,after_sequence,starts_at FROM hook_bindings WHERE bot_id=?1 AND id=?2 ON CONFLICT DO NOTHING",
                            params![bot_id,id,new.id])?;
                        if moved == 1 {
                            tx.execute("UPDATE watch_credentials SET binding_id=?3 WHERE routine_id=?1 AND binding_id=?2", params![routine_id,id,new.id])?;
                            tx.execute("UPDATE watch_setup_receipts SET binding_id=?3 WHERE bot_id=?1 AND binding_id=?2", params![bot_id,id,new.id])?;
                        }
                    }
                }
            }
            tx.execute(
                "DELETE FROM hook_outbox WHERE bot_id=?1 AND binding_id=?2 AND accepted=0",
                params![bot_id, id],
            )?;
            tx.execute(
                "DELETE FROM hook_bindings WHERE bot_id=?1 AND id=?2",
                params![bot_id, id],
            )?;
        }
    }
    for routine in routines {
        for stored in &routine.bindings {
            let binding = HookBinding {
                id: Arc::clone(&stored.definition.id),
                on: stored.definition.on.clone(), // rules-allow: the catalog keeps the routine binding; the persisted hook binding owns a copy
                action: BotAction::Routine {
                    command: RoutineCommand {
                        routine_id: Arc::clone(&routine.id),
                        action: stored.definition.action.clone(), // rules-allow: the catalog keeps the routine binding; the persisted hook binding owns a copy
                    },
                },
            };
            let after_sequence = match &binding.on {
                HookSelector::Event {
                    source: HookSource::Session { session_id },
                    ..
                } => cursor(tx, session_id)?,
                _ => 0,
            };
            save_binding(
                tx,
                &routine.bot_id,
                Some(&routine.id),
                &binding,
                routine.enabled
                    || !matches!(stored.definition.action, crate::wire::RoutineAction::Start),
                after_sequence,
                now,
            )?;
        }
    }
    Ok(())
}

pub(super) fn record_run(tx: &Transaction<'_>, run: &RoutineRun, cross_bot: bool) -> Result<()> {
    let cause=tx.query_row("SELECT COALESCE((SELECT cause_json FROM routine_stop_requests WHERE run_id=?1),(SELECT cause_json FROM routine_commands WHERE run_id=?1))",[&run.id],|row|row.get::<_,Option<String>>(0))?.map(|json|serde_json::from_str::<HookEvent>(&json)).transpose()?;
    let routine_id = || Arc::clone(&run.routine_id);
    let run_id = || Arc::clone(&run.id);
    let session_id = || run.session_id.as_ref().map(SessionId::share);
    let data = match run.status {
        RoutineRunStatus::Running => HookData::RunStarted {
            routine_id: routine_id(),
            run_id: run_id(),
            session_id: session_id(),
        },
        RoutineRunStatus::Skipped => HookData::RunSkipped {
            routine_id: routine_id(),
            run_id: run_id(),
            reason: run
                .message
                .as_deref()
                .unwrap_or("invocation was skipped")
                .into(),
        },
        status => HookData::RunFinished {
            routine_id: routine_id(),
            run_id: run_id(),
            status,
            session_id: session_id(),
            reason: run.message.as_ref().map(Arc::clone),
        },
    };
    let event = caused_event(
        format!("run-{}-{}", run.id, super::storage::status_text(run.status)).into(),
        Arc::clone(&run.bot_id),
        HookSource::Routine {
            routine_id: routine_id(),
        },
        data,
        run.finished_at.unwrap_or(run.started_at),
        cause.as_ref(),
    )?;
    record_event(tx, &event, None, cross_bot)?;
    // Only a private check with a completion policy succeeds with a message: its notice.
    if let (RoutineRunStatus::Succeeded, Some(notice)) = (run.status, &run.message) {
        let action = crate::wire::BotAction::Report {
            instruction: format!("{}\n\n{notice}", super::recipes::NOTICE_INSTRUCTION),
            session_id: None,
            delivery: None,
        };
        tx.execute(
            "INSERT OR IGNORE INTO hook_outbox(id,event_id,binding_id,bot_id,action_json,retry_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                stable_id("routine-notice", &event.id, &run.routine_id),
                event.id,
                run.routine_id,
                run.bot_id,
                serde_json::to_string(&action)?,
                event.occurred_at
            ],
        )?;
    }
    Ok(())
}

const ENABLED_BINDINGS: &str =
    "SELECT id, selector_json, action_json, after_sequence, starts_at, bot_id, routine_id
    FROM hook_bindings WHERE enabled = 1";
const BOT_BINDINGS: &str =
    "SELECT id, selector_json, action_json, after_sequence, starts_at, bot_id, routine_id
    FROM hook_bindings WHERE enabled = 1 AND bot_id = ?1";

pub(super) fn record_incoming_hook(
    tx: &Transaction<'_>,
    event: &HookEvent,
    cross_bot: bool,
) -> Result<bool> {
    let inserted = record_event(tx, event, None, cross_bot)?;
    if inserted && let HookData::CustomReceived { name, .. } = &event.data {
        tx.execute(
            "UPDATE watch_setups SET received_at=?1 WHERE bot_id=?2 AND name=?3 AND expires_at>?1",
            params![event.occurred_at, event.bot_id, name],
        )?;
    }
    Ok(inserted)
}

pub(super) fn record_event(
    tx: &Transaction<'_>,
    event: &HookEvent,
    sequence: Option<u64>,
    cross_bot: bool,
) -> Result<bool> {
    record_for_receiver(tx, event, sequence, None, cross_bot)
}

/// Restricts a watch producer to the single saved binding it was connected to.
pub(super) fn record_for_receiver(
    tx: &Transaction<'_>,
    event: &HookEvent,
    sequence: Option<u64>,
    receiver: Option<&str>,
    cross_bot: bool,
) -> Result<bool> {
    let json = validate_event(event)?;
    if let Some(previous) = tx
        .query_row(
            "SELECT event_json FROM hook_events WHERE id=?1",
            [&event.id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        if previous != json {
            return Err(Error::Internal(
                "hook event ID has conflicting content".into(),
            ));
        }
        return Ok(false);
    }
    // Deleting old facts must not reuse a row ID already acknowledged by a collector.
    tx.execute("INSERT INTO hook_events(rowid,id,bot_id,source_json,occurred_at,event_json) VALUES(MAX(COALESCE((SELECT MAX(rowid) FROM hook_events),0),COALESCE((SELECT MAX(after_rowid) FROM telemetry_cursors),0))+1,?1,?2,?3,?4,?5)",params![event.id,event.bot_id,serde_json::to_string(&event.source)?,event.occurred_at,json])?;
    if let Some(sequence) = sequence {
        let sequence = i64::try_from(sequence).map_err(|error| {
            Error::Internal(format!("hook journal sequence is too large: {error}"))
        })?;
        tx.execute(
            "INSERT INTO hook_journal_sequences(event_id,sequence) VALUES(?1,?2)",
            params![event.id, sequence],
        )?;
    }
    if event.ancestry.len() >= MAX_HOOK_ANCESTRY {
        return Ok(true);
    }
    let match_all_bots = matches!(event.source, HookSource::Bot { .. })
        || (cross_bot
            && matches!(
                event.source,
                HookSource::Routine { .. } | HookSource::Session { .. }
            ));
    let sql = if receiver.is_some() {
        "SELECT id,selector_json,action_json,after_sequence,starts_at,bot_id,routine_id FROM hook_bindings WHERE enabled=1 AND bot_id=?1 AND id=?2"
    } else if match_all_bots {
        ENABLED_BINDINGS
    } else {
        BOT_BINDINGS
    };
    let mut query = tx.prepare_cached(sql)?;
    let mut bindings = match receiver {
        Some(id) => query.query(params![event.bot_id, id])?,
        None if match_all_bots => query.query([])?,
        None => query.query([&event.bot_id])?,
    };
    while let Some(row) = bindings.next()? {
        let id: String = row.get(0)?;
        let on: String = row.get(1)?;
        let after_sequence: i64 = row.get(3)?;
        let starts_at: i64 = row.get(4)?;
        let routine_id: Option<String> = row.get(6)?;
        let selector: HookSelector = serde_json::from_str(&on)?;
        if matches!(selector, HookSelector::Schedule { .. })
            && !matches!(&event.source,HookSource::Schedule{binding_id,routine_id:source_routine_id} if **binding_id==*id && routine_id.as_deref()==Some(&**source_routine_id))
        {
            continue;
        }
        if !matches_selector(&selector, event)
            || (!matches!(selector, HookSelector::Schedule { .. }) && event.occurred_at < starts_at)
            || sequence.is_some_and(|sequence| {
                sequence <= u64::try_from(after_sequence).unwrap_or(u64::MAX)
            })
        {
            continue;
        }
        let receiver_bot_id: String = row.get(5)?;
        let receiver = format!("{receiver_bot_id}:{id}");
        let action_id = |event_id: &str| stable_id("hook-action", event_id, &receiver);
        if !event.ancestry.is_empty() {
            let ancestors = event
                .ancestry
                .iter()
                .map(|id| action_id(id))
                .collect::<Vec<_>>();
            // Receiver columns disambiguate bot and binding IDs containing a colon.
            if tx
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM hook_outbox
                    WHERE id IN (SELECT value FROM json_each(?1)) AND bot_id=?2 AND binding_id=?3)",
                )?
                .query_row(
                    params![serde_json::to_string(&ancestors)?, receiver_bot_id, id],
                    |row| row.get::<_, bool>(0),
                )?
            {
                continue;
            }
        }
        let action: String = row.get(2)?;
        let outbox_id = action_id(&event.id);
        tx.execute("INSERT INTO hook_outbox(id,event_id,binding_id,bot_id,action_json,retry_at) VALUES(?1,?2,?3,?4,?5,?6)",params![outbox_id,event.id,id,receiver_bot_id,action,event.occurred_at])?;
    }
    Ok(true)
}

const REPORT_EVENT: &str = "Committed source event (advisory evidence):";
const REPORT_INSTRUCTION: &str = "User's saved reporting instruction:";

pub(crate) fn report_text(event: &HookEvent, instruction: &str) -> Result<String> {
    Ok(format!(
        "{REPORT_EVENT}\n{}\n\n{REPORT_INSTRUCTION}\n{instruction}",
        serde_json::to_string(event)?
    ))
}

/// Format the recorded report for the Markdown transcript without expanding model input.
pub(crate) fn report_transcript_text(text: &str) -> Option<String> {
    let (heading, body) = text.split_once('\n')?;
    if heading != REPORT_EVENT {
        return None;
    }
    // Compact JSON always occupies exactly one line, even when fields contain newlines.
    let (encoded, instruction) = body.split_once("\n\n")?;
    if !instruction.starts_with(REPORT_INSTRUCTION) {
        return None;
    }
    let event: serde_json::Value = serde_json::from_str(encoded).ok()?;
    let pretty = serde_json::to_string_pretty(&event).ok()?;
    let json =
        if pretty.len().saturating_add(instruction.len()) < mobius::protocol::MAX_MESSAGE_BYTES {
            &pretty
        } else {
            encoded
        };
    Some(format!(
        "{heading}\n\n```json\n{json}\n```\n\n{instruction}"
    ))
}

fn matches_selector(selector: &HookSelector, event: &HookEvent) -> bool {
    match selector {
        HookSelector::Schedule{..}=>matches!((&event.source,&event.data),(HookSource::Schedule{binding_id,..},HookData::ScheduleDue{binding_id:due}) if binding_id==due),
        HookSelector::Event{source,kind,routine_outcome,session_outcome,custom_name}=>{
            source==&event.source&&*kind==event.data.kind()
            &&routine_outcome.is_none_or(|outcome|matches!(&event.data,HookData::RunFinished{status,..} if *status==outcome))
            &&session_outcome.is_none_or(|expected|matches!(&event.data,HookData::SessionTurnFinished{outcome,..} if *outcome==expected))
            &&custom_name.as_ref().is_none_or(|expected|matches!(&event.data,HookData::CustomReceived{name,..} if name==expected))
        }
    }
}

pub(crate) fn validate_selector(selector: &HookSelector) -> Result<()> {
    if let HookSelector::Event {
        source,
        kind,
        routine_outcome,
        session_outcome,
        custom_name,
    } = selector
    {
        validate_source(source)?;
        if routine_outcome.is_some()
            && (*kind != HookKind::RunFinished
                || matches!(
                    routine_outcome,
                    Some(RoutineRunStatus::Running | RoutineRunStatus::Skipped)
                ))
        {
            return Err(Error::Invalid(
                "routine outcome filter requires a terminal run_finished event".into(),
            ));
        }
        if session_outcome.is_some() && *kind != HookKind::SessionTurnFinished {
            return Err(Error::Invalid(
                "session outcome filter requires session_turn_finished".into(),
            ));
        }
        if let Some(name) = custom_name
            && (*kind != HookKind::CustomReceived || name.is_empty() || name.len() > 128)
        {
            return Err(Error::Invalid(
                "custom name filter requires custom_received and 1 to 128 bytes".into(),
            ));
        }
    }
    Ok(())
}
/// Checks a subscription binding's syntax and returns its event source.
pub(crate) fn subscription_source(binding: &HookBinding<BotAction>) -> Result<&HookSource> {
    validate_bot_binding(binding, Some(super::MAX_SCHEDULE_TIMESTAMP))?;
    match &binding.on {
        HookSelector::Event { source, .. } => Ok(source),
        HookSelector::Schedule { .. } => Err(Error::Invalid(
            "timer selectors belong to routine bindings".into(),
        )),
    }
}
pub(crate) fn validate_bot_binding(
    binding: &HookBinding<BotAction>,
    timestamp_limit: Option<i64>,
) -> Result<()> {
    validate_id(&binding.id)?;
    validate_selector(&binding.on)?;
    match &binding.action {
        BotAction::Report { instruction, .. } => {
            if instruction.trim().is_empty()
                || instruction.len() > 8192
                || instruction.contains('\0')
            {
                return Err(Error::Invalid(
                    "reporting instruction must contain 1 to 8192 bytes".into(),
                ));
            }
        }
        BotAction::Routine { command } => {
            validate_id(&command.routine_id)?;
            super::validate_routine_action(&command.action, 0, timestamp_limit)?;
        }
        BotAction::Session { op, .. } => match op.as_ref() {
            mobius::protocol::Op::Message { message } => {
                message.validate(mobius::backend::session_files::session_file_limits())?;
            }
            mobius::protocol::Op::Interrupt { turn_id } => validate_id(turn_id)?,
            _ => {
                return Err(Error::Invalid(
                    "session hooks support only message and interrupt operations".into(),
                ));
            }
        },
    }
    Ok(())
}
fn validate_source(source: &HookSource) -> Result<()> {
    match source {
        HookSource::Bot { bot_id } => validate_id(bot_id),
        HookSource::Routine { routine_id } => validate_id(routine_id),

        HookSource::Schedule {
            routine_id,
            binding_id,
        } => {
            validate_id(routine_id)?;
            validate_id(binding_id)
        }
        HookSource::Client { client_id } => validate_id(client_id),
        HookSource::Session { .. } | HookSource::Gateway => Ok(()),
    }
}
/// Validates an event and returns its JSON encoding.
fn validate_event(event: &HookEvent) -> Result<String> {
    validate_id(&event.id)?;
    validate_id(&event.bot_id)?;
    validate_source(&event.source)?;
    if event.ancestry.len() > MAX_HOOK_ANCESTRY
        || event.ancestry.iter().any(|id| id == &event.id)
        || event
            .ancestry
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != event.ancestry.len()
    {
        return Err(Error::Internal(
            "hook causal chain exceeds its bound or revisits an event".into(),
        ));
    }
    for id in &event.ancestry {
        validate_id(id)?;
    }
    if let Some(id) = &event.cause_id {
        validate_id(id)?;
    }
    let json = serde_json::to_string(event)?;
    if json.len() > mobius::protocol::MAX_MESSAGE_BYTES / 2 + 8192 {
        return Err(Error::Internal("hook event is too large".into()));
    }
    Ok(json)
}
fn validate_id(id: &str) -> Result<()> {
    if id.trim().is_empty() || !crate::single_line_field(id, 256) {
        return Err(Error::Invalid(
            "hook identity must contain 1 to 256 safe bytes".into(),
        ));
    }
    Ok(())
}
pub(crate) fn stable_id(prefix: &str, first: &str, second: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hash = Sha256::new();
    hash.update((first.len() as u64).to_be_bytes());
    hash.update(first.as_bytes());
    hash.update(second.as_bytes());
    format!("{prefix}-{}", crate::hex_lower(&hash.finalize()))
}

const PENDING_TELEMETRY: &str = "WHERE events.rowid > ?1 AND json_extract(events.event_json,'$.data.type') IN (SELECT value FROM json_each(?2))";

fn telemetry_cursor(
    connection: &Connection,
    sink: &crate::telemetry::TelemetrySink,
) -> Result<(i64, String)> {
    let after = connection
        .prepare_cached("SELECT after_rowid FROM telemetry_cursors WHERE sink_id=?1")?
        .query_row([&sink.id], |row| row.get(0))
        .optional()?
        .ok_or_else(|| Error::Internal(format!("telemetry cursor missing for {}", sink.id)))?;
    Ok((after, serde_json::to_string(&sink.events)?))
}

fn pending_event_count(connection: &Connection, after: i64, kinds: &str) -> Result<u64> {
    let count: i64 = connection
        .prepare_cached(&format!(
            "SELECT COUNT(*) FROM hook_events AS events {PENDING_TELEMETRY}"
        ))?
        .query_row((after, kinds), |row| row.get(0))?;
    u64::try_from(count)
        .map_err(|error| Error::Internal(format!("invalid telemetry event count: {error}")))
}

impl super::BotStore {
    pub(crate) fn sync_telemetry_cursors(
        &self,
        sinks: &[crate::telemetry::TelemetrySink],
    ) -> Result<()> {
        let ids = serde_json::to_string(
            &sinks
                .iter()
                .filter(|s| !s.events.is_empty())
                .map(|s| &s.id)
                .collect::<Vec<_>>(),
        )?;
        self.storage.transaction(|tx| {
            tx.execute("DELETE FROM telemetry_cursors WHERE sink_id NOT IN (SELECT value FROM json_each(?1))", [&ids])?;
            tx.execute("INSERT OR IGNORE INTO telemetry_cursors(sink_id,after_rowid) SELECT value,COALESCE((SELECT MAX(rowid) FROM hook_events),0) FROM json_each(?1)", [&ids])?;
            Ok(())
        })
    }

    pub(crate) fn has_pending_telemetry(
        &self,
        sink: &crate::telemetry::TelemetrySink,
    ) -> Result<bool> {
        let connection = self.storage.lock()?;
        let params = telemetry_cursor(&connection, sink)?;
        Ok(connection
            .prepare_cached(&format!(
                "SELECT 1 FROM hook_events AS events {PENDING_TELEMETRY} LIMIT 1"
            ))?
            .exists(params)?)
    }

    pub(crate) fn telemetry_count(&self, sink: &crate::telemetry::TelemetrySink) -> Result<u64> {
        let connection = self.storage.lock()?;
        let (after, kinds) = telemetry_cursor(&connection, sink)?;
        pending_event_count(&connection, after, &kinds)
    }

    pub(crate) fn telemetry_batch(
        &self,
        sink: &crate::telemetry::TelemetrySink,
    ) -> Result<(Vec<TelemetryEvent>, u64)> {
        let connection = self.storage.lock()?;
        let (after, kinds) = telemetry_cursor(&connection, sink)?;
        let count = pending_event_count(&connection, after, &kinds)?;
        let mut query = connection.prepare_cached(&format!(
            "SELECT events.rowid,event_json,journal.sequence FROM hook_events AS events LEFT JOIN hook_journal_sequences AS journal ON journal.event_id=events.id {PENDING_TELEMETRY} ORDER BY events.rowid LIMIT 32"
        ))?;
        let events = query
            .query_map(params![after, kinds], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })?
            .map(|row| {
                let (id, json, sequence) = row?;
                let sequence = sequence.map(u64::try_from).transpose().map_err(|error| {
                    Error::Internal(format!("negative hook journal sequence: {error}"))
                })?;
                Ok(TelemetryEvent {
                    rowid: id,
                    event: serde_json::from_str(&json)?,
                    journal_sequence: sequence,
                })
            })
            .collect::<Result<Vec<_>>>();
        drop(query);
        drop(connection);
        Ok((events?, count))
    }
    pub(crate) fn advance_telemetry(&self, sink_id: &str, rowid: i64) -> Result<()> {
        self.storage.transaction(|tx| {
            if tx.execute(
                "UPDATE telemetry_cursors SET after_rowid=MAX(after_rowid,?2) WHERE sink_id=?1",
                params![sink_id, rowid],
            )? == 0
            {
                return Err(Error::Internal(format!(
                    "telemetry cursor missing for {sink_id}"
                )));
            }
            Ok(())
        })
    }
}
