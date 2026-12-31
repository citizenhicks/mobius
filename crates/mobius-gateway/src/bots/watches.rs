//! A paired client connects one named event binding to an HTTPS producer.

use crate::auth::MAX_CLIENT_CREDENTIAL_BYTES;
use crate::wire::{
    ReceiverAuth, ReceiverSecretSource, SignedContent, WatchDelivery, WatchSample,
    WebhookReceiverConfig,
};
use base64::engine::general_purpose::STANDARD;
use std::sync::Arc;
use uuid::Uuid;

use rusqlite::{Connection, OptionalExtension as _, Transaction, params};
use serde_json::Value;

use super::events::{record_for_receiver, stable_id};
use super::storage::BotStorage;
#[cfg(test)]
use crate::auth::credential_matches;
use crate::auth::{digest, random_secret};
use crate::wire::{HookData, HookEvent, HookKind, HookSelector, HookSource};
use crate::{Error, Result};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Receipt {
    Accepted,
    Filtered,
    Duplicate,
    Unknown,
    Conflict,
    Limited,
    Busy,
}

const MAX_EVENTS_PER_HOUR: i64 = 30;
const NAMED_BINDINGS: &str = "SELECT bot_id,id,selector_json FROM hook_bindings WHERE routine_id=?1
    AND json_extract(selector_json,'$.kind')='custom_received'
    AND json_type(selector_json,'$.custom_name')='text'
    AND json_extract(action_json,'$.command.action.type')='start'";

struct NamedBinding {
    bot: String,
    binding: String,
    name: String,
}

struct Watch {
    bot_id: Arc<str>,
    binding: String,
    selector: String,
    digest: [u8; 32],
    enabled: bool,
    window_start: i64,
    window_count: i64,
}

impl super::BotStore {
    pub(crate) fn prepare_watch(
        &self,
        bot: &str,
        name: &str,
        client_id: &str,
        now: i64,
    ) -> Result<Arc<str>> {
        let _catalog = self.lock_state()?;
        let state = self.current_state()?;
        super::reject_bot_mutation_if_deleting(&state)?;
        super::stored_bot(&state, bot)?;
        self.storage.prepare_watch(bot, name, client_id, now)
    }
}

impl BotStorage {
    pub(super) fn prepare_watch(
        &self,
        bot: &str,
        name: &str,
        client_id: &str,
        now: i64,
    ) -> Result<Arc<str>> {
        if name.trim().is_empty() || name.len() > 128 {
            return Err(Error::Invalid(
                "Custom hook names must contain 1 to 128 bytes".into(),
            ));
        }
        let id: Arc<str> = Uuid::new_v4().to_string().into();
        let secret = random_secret(2);
        self.transaction(|tx| {
            tx.execute("DELETE FROM watch_setups WHERE expires_at<=?1", [now])?;
            let inserted = tx.execute(
                "INSERT INTO watch_setups(id,bot_id,name,digest,expires_at)
                SELECT ?1,?2,?3,?4,?5 WHERE (SELECT COUNT(*) FROM watch_setups WHERE bot_id=?2)<64",
                params![id, bot, name, digest(&secret), now + 3600],
            )?;
            if inserted == 0 {
                return Err(Error::Invalid(
                    "Too many open watch setups for this Bot".into(),
                ));
            }
            tx.execute(
                "INSERT INTO watch_setup_owners(id,client_id) VALUES(?1,?2)",
                params![id, client_id],
            )?;
            Ok(())
        })?;
        Ok(id)
    }

    pub(crate) fn setup_owner(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .lock()?
            .query_row(
                "SELECT client_id FROM watch_setup_owners WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn watch_setup_status(&self, id: &str, now: i64) -> Result<Option<i64>> {
        let conn = self.lock()?;
        setup_status(&conn, id, now)
    }

    /// Run a sample through local event matching without publishing the event or its actions.
    pub(crate) fn test_watch_setup(&self, id: &str, now: i64) -> Result<Option<i64>> {
        self.transaction(|tx| {
            let previous = setup_status(tx, id, now)?;
            let (bot, name): (Arc<str>, String) = tx.query_row(
                "SELECT bot_id,name FROM watch_setups WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let event = HookEvent {
                id: Uuid::new_v4().to_string().into(),
                bot_id: Arc::clone(&bot),
                source: HookSource::Bot { bot_id: bot },
                occurred_at: now,
                cause_id: None,
                ancestry: Vec::new(),
                data: HookData::CustomReceived {
                    name,
                    data: serde_json::json!({}),
                },
            };
            tx.execute_batch("SAVEPOINT sample_watch")?;
            tx.execute("UPDATE watch_setups SET received_at=NULL WHERE id=?1", [id])?;
            super::events::record_incoming_hook(tx, &event, false)?;
            let matched = setup_status(tx, id, now)? == Some(now);
            tx.execute_batch("ROLLBACK TO sample_watch; RELEASE sample_watch")?;
            if !matched {
                return Err(Error::Invalid(
                    "The test event did not match this watch".into(),
                ));
            }
            Ok(previous)
        })
    }

    pub(crate) fn connect_watch(&self, routine: &str, supplied: Option<String>) -> Result<String> {
        self.transaction(|tx| issue_credential(tx, routine, supplied))
    }

    pub(crate) fn disconnect_watch(&self, routine: &str) -> Result<()> {
        self.transaction(|tx| {
            tx.execute("DELETE FROM watch_setups WHERE id=?1", [routine])?;
            // Local emit still uses the binding and its filters. Invalidate remote
            // proofs in flight and forget the signing key while retaining its format.
            tx.execute("UPDATE watch_credentials SET digest=?2 WHERE routine_id=?1",
                params![routine, digest(&random_secret(2))])?;
            tx.execute("UPDATE watch_profiles SET signing_key=NULL WHERE id=?1", [routine])?;
            tx.execute("INSERT OR IGNORE INTO disconnected_watches SELECT routine_id FROM watch_credentials WHERE routine_id=?1", [routine])?;
            Ok(())
        })
    }

    /// Replace the accepted event names of a saved receiver, keeping its credential.
    pub(crate) fn set_watch_events(&self, routine: &str, events: Vec<String>) -> Result<()> {
        if events.len() > 32
            || events
                .iter()
                .any(|name| name.is_empty() || name.len() > 128)
        {
            return Err(Error::Invalid("Invalid event names".into()));
        }
        self.transaction(|tx| {
            let mut config = receiver_config(tx, routine)?;
            config.events = events;
            // A new revision drops deliveries verified against the earlier filter.
            if tx.execute(
                "UPDATE watch_profiles SET config=?2, revision=?3 WHERE id=?1",
                params![
                    routine,
                    serde_json::to_string(&config)?,
                    Uuid::new_v4().to_string()
                ],
            )? != 1
            {
                return Err(Error::Invalid("This watch has no receiver settings".into()));
            }
            Ok(())
        })
    }

    /// Authenticate before reserving memory for the request body.
    #[cfg(test)]
    pub(crate) fn watch_credential_matches(&self, routine: &str, bearer: &str) -> Result<bool> {
        let hash: Option<[u8; 32]> = self
            .lock()?
            .query_row(
                "SELECT digest FROM watch_credentials WHERE routine_id=?1 UNION ALL SELECT digest FROM watch_setups WHERE id=?1 AND expires_at>?2 AND digest IS NOT NULL",
                params![routine,chrono::Utc::now().timestamp()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hash.is_some_and(|stored| credential_matches(bearer, &stored)))
    }

    #[cfg(test)]
    pub(crate) fn receive_watch(
        &self,
        routine: &str,
        bearer: &str,
        key: Option<&str>,
        data: Value,
        now: i64,
    ) -> Result<Receipt> {
        let mut data = data;
        data.sort_all_objects();
        let fingerprint = payload_digest(&data)?;
        self.transaction(|tx| admit(tx, routine, &digest(bearer), key, fingerprint, data, now))
    }
}

fn setup_status(conn: &Connection, id: &str, now: i64) -> Result<Option<i64>> {
    conn.query_row(
        "SELECT received_at FROM watch_setups WHERE id=?1 AND expires_at>?2",
        params![id, now],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| Error::Invalid("Watch setup expired or closed. Connect the hook again.".into()))
}

pub(super) fn activate_setup(tx: &Transaction<'_>, id: &str, now: i64) -> Result<()> {
    let NamedBinding { bot, binding, name } = named_binding(tx, id)?;
    let setup = tx.query_row(
        "SELECT digest,expires_at FROM watch_setups WHERE id=?1 AND bot_id=?2 AND name=?3 AND expires_at>?4",
        params![id, bot, name, now],
        |row| Ok((row.get::<_, Option<[u8;32]>>(0)?, row.get::<_,i64>(1)?)),
    ).optional()?;
    let Some((hash, expires_at)) = setup else {
        return Err(Error::Invalid(
            "This hook setup expired or its Bot or event name changed. Connect it again.".into(),
        ));
    };
    if let Some(hash) = hash {
        tx.execute(
            "INSERT INTO watch_credentials(routine_id,bot_id,binding_id,digest,window_start,window_count)
             SELECT ?1,?2,?3,?4,?5,COUNT(*) FROM watch_setup_receipts WHERE setup_id=?1",
            params![id, bot, binding, hash, expires_at - 3600],
        )?;
        // A local sender needs the binding and its deduplication history. Only an
        // explicitly configured HTTP receiver has a signing or bearer credential.
        tx.execute(
            "INSERT INTO disconnected_watches(routine_id)
             SELECT ?1 WHERE NOT EXISTS(SELECT 1 FROM watch_profiles WHERE id=?1)",
            [id],
        )?;
        tx.execute(
            "UPDATE watch_setup_receipts SET bot_id=?2,binding_id=?3,setup_id=NULL WHERE setup_id=?1",
            params![id, bot, binding],
        )?;
    }
    tx.execute("DELETE FROM watch_setups WHERE id=?1", [id])?;
    Ok(())
}

fn named_binding(tx: &Transaction<'_>, routine: &str) -> Result<NamedBinding> {
    let mut query = tx.prepare_cached(NAMED_BINDINGS)?;
    let mut rows = query.query([routine])?;
    let row = rows
        .next()?
        .ok_or_else(|| Error::Invalid("Choose a named event watch to connect".into()))?;
    let bot: String = row.get(0)?;
    let binding: String = row.get(1)?;
    let selector: HookSelector = serde_json::from_str(&row.get::<_, String>(2)?)?;
    let HookSelector::Event {
        source: HookSource::Bot { bot_id },
        custom_name: Some(name),
        ..
    } = selector
    else {
        return Err(Error::Invalid("Choose a named event from this Bot".into()));
    };
    if *bot_id != bot || rows.next()?.is_some() {
        return Err(Error::Invalid(
            "Connect a single named event from this Bot".into(),
        ));
    }
    Ok(NamedBinding { bot, binding, name })
}

fn receiver_config(conn: &Connection, id: &str) -> Result<WebhookReceiverConfig> {
    let json: Option<String> = conn
        .query_row("SELECT config FROM watch_profiles WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(json
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?
        .unwrap_or_default())
}

fn receiver_secret(config: &WebhookReceiverConfig, supplied: Option<String>) -> Result<String> {
    let key = match (supplied, config.secret_source) {
        (Some(key), _) => key,
        (None, ReceiverSecretSource::Generated) => random_secret(2),
        (None, ReceiverSecretSource::Provided) => {
            return Err(Error::Invalid(
                "Paste the signing secret from the sender".into(),
            ));
        }
    };
    if key.is_empty()
        || key.len() > MAX_CLIENT_CREDENTIAL_BYTES
        || key.chars().any(char::is_control)
    {
        return Err(Error::Invalid("Invalid webhook secret".into()));
    }
    if matches!(
        &config.auth,
        ReceiverAuth::HmacSha256 {
            content: SignedContent::IdTimestampBody,
            ..
        }
    ) {
        use base64::Engine as _;
        let encoded = key.strip_prefix("whsec_").unwrap_or(&key);
        if STANDARD
            .decode(encoded)
            .map_or(true, |bytes| bytes.is_empty())
        {
            return Err(Error::Invalid(
                "Use the base64 signing secret from the sender".into(),
            ));
        }
    }
    Ok(key)
}

fn issue_credential(
    tx: &Transaction<'_>,
    routine: &str,
    supplied: Option<String>,
) -> Result<String> {
    let NamedBinding { bot, binding, .. } = named_binding(tx, routine)?;
    let profile = receiver_config(tx, routine)?;
    let secret = receiver_secret(&profile, supplied)?;
    let signing_key = matches!(profile.auth, ReceiverAuth::HmacSha256 { .. }).then_some(&secret);
    tx.execute(
        "UPDATE watch_profiles SET revision=?2, signing_key=?3 WHERE id=?1",
        params![routine, Uuid::new_v4().to_string(), signing_key],
    )?;
    tx.execute(
        "DELETE FROM disconnected_watches WHERE routine_id=?1",
        [routine],
    )?;
    tx.execute(
        "INSERT INTO watch_credentials(routine_id,bot_id,binding_id,digest) VALUES(?1,?2,?3,?4)
         ON CONFLICT(routine_id) DO UPDATE SET bot_id=excluded.bot_id,binding_id=excluded.binding_id,digest=excluded.digest",
        params![routine, bot, binding, digest(&secret)]
    )?;
    Ok(secret)
}

fn admit(
    tx: &Transaction<'_>,
    routine: &str,
    proof: &[u8; 32],
    key: Option<&str>,
    fingerprint: [u8; 32],
    data: Value,
    now: i64,
) -> Result<Receipt> {
    let watch = saved_watch(tx, routine)?;
    // Rotation, activation, pause and deletion can race the HTTP body read.
    let hash = match &watch {
        Some(watch) => Some(watch.digest),
        None => tx.query_row(
            "SELECT digest FROM watch_setups WHERE id=?1 AND expires_at>?2 AND digest IS NOT NULL",
            params![routine, now], |row| row.get(0),
        ).optional()?,
    };
    if hash.as_ref() != Some(proof) {
        return Ok(Receipt::Unknown);
    }
    let id: Arc<str> = key
        .map_or_else(
            || format!("watch-{}", Uuid::new_v4()),
            |key| stable_id("watch", routine, key),
        )
        .into();
    if key.is_some()
        && let Some(previous) = replay_receipt(tx, &id, &fingerprint)?
    {
        return Ok(previous);
    }
    let Some(watch) = watch else {
        let inserted = tx.execute(
            "INSERT INTO watch_setup_receipts(event_id,payload_digest,setup_id)
             SELECT ?1,?2,?3 WHERE (SELECT COUNT(*) FROM watch_setup_receipts WHERE setup_id=?3)<?4",
            params![id, fingerprint, routine, MAX_EVENTS_PER_HOUR],
        )?;
        if inserted == 0 {
            return Ok(Receipt::Limited);
        }
        tx.execute(
            "UPDATE watch_setups SET received_at=?1 WHERE id=?2",
            params![now, routine],
        )?;
        return Ok(Receipt::Accepted);
    };
    if !watch.enabled {
        return Ok(Receipt::Accepted);
    }
    let HookSelector::Event {
        kind: HookKind::CustomReceived,
        source: HookSource::Bot { bot_id },
        custom_name: Some(name),
        ..
    } = serde_json::from_str(&watch.selector)?
    else {
        return Ok(Receipt::Unknown);
    };
    if bot_id != watch.bot_id {
        return Ok(Receipt::Unknown);
    }
    let (start, count) = if now.saturating_sub(watch.window_start) >= 3600 {
        (now, 0)
    } else {
        (watch.window_start, watch.window_count)
    };
    if count >= MAX_EVENTS_PER_HOUR {
        return Ok(Receipt::Limited);
    }
    // Carry a bounded backlog over the hour boundary when the session is busy.
    let full = tx.query_row(
        "SELECT COUNT(*) >= ?3 FROM (SELECT 1 FROM hook_outbox WHERE bot_id=?1 AND binding_id=?2
         AND accepted=0 AND retry_at IS NOT NULL LIMIT ?3)",
        params![watch.bot_id, watch.binding, MAX_EVENTS_PER_HOUR],
        |row| row.get::<_, bool>(0),
    )?;
    if full {
        return Ok(Receipt::Busy);
    }
    let event = HookEvent {
        id,
        source: HookSource::Bot { bot_id },
        bot_id: watch.bot_id,
        cause_id: None,
        ancestry: Vec::new(),
        occurred_at: now,
        data: HookData::CustomReceived { name, data },
    };
    record_for_receiver(tx, &event, None, Some(&watch.binding), false)?;
    if key.is_some() {
        tx.execute(
            "INSERT INTO watch_event_digests(event_id,payload_digest) VALUES(?1,?2)",
            params![event.id, fingerprint],
        )?;
    }
    tx.execute(
        "UPDATE watch_credentials SET window_start=?2,window_count=?3 WHERE routine_id=?1",
        params![routine, start, count + 1],
    )?;
    Ok(Receipt::Accepted)
}

fn saved_watch(tx: &Transaction<'_>, routine: &str) -> Result<Option<Watch>> {
    tx.query_row(
        "SELECT w.digest,b.bot_id,b.id,b.enabled,b.selector_json,w.window_start,w.window_count
         FROM watch_credentials w JOIN hook_bindings b ON b.bot_id=w.bot_id AND b.id=w.binding_id
         AND b.routine_id=w.routine_id WHERE w.routine_id=?1
         AND json_extract(b.action_json,'$.command.action.type')='start'",
        [routine],
        |r| {
            Ok(Watch {
                digest: r.get(0)?,
                bot_id: r.get(1)?,
                binding: r.get(2)?,
                enabled: r.get(3)?,
                selector: r.get(4)?,
                window_start: r.get(5)?,
                window_count: r.get(6)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn replay_receipt(
    tx: &Transaction<'_>,
    id: &str,
    fingerprint: &[u8; 32],
) -> Result<Option<Receipt>> {
    let prior: Option<[u8; 32]> = tx
        .query_row(
            "SELECT payload_digest FROM watch_setup_receipts WHERE event_id=?1
         UNION ALL SELECT payload_digest FROM watch_event_digests WHERE event_id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(prior.map(|prior| {
        if &prior == fingerprint {
            Receipt::Duplicate
        } else {
            Receipt::Conflict
        }
    }))
}

// A receipt retains only a bounded fingerprint of the key-sorted payload.
pub(crate) fn payload_digest(data: &Value) -> Result<[u8; 32]> {
    use sha2::{Digest as _, Sha256};
    let mut hash = Sha256::new();
    serde_json::to_writer(crate::HashWriter(&mut hash), data)?;
    Ok(hash.finalize().into())
}

#[derive(Clone, Copy)]
enum Sender {
    Local,
    Http,
}

pub(crate) struct ReceiverHistory {
    pub(crate) connected: bool,
    pub(crate) secret_source: ReceiverSecretSource,
    pub(crate) events: Vec<String>,
    pub(crate) deliveries: Vec<WatchDelivery>,
}

pub(crate) struct Receiver {
    pub digest: [u8; 32],
    pub revision: Option<String>,
    pub config: WebhookReceiverConfig,
    pub signing_key: Option<String>,
    pub is_draft: bool,
}

impl BotStorage {
    /// Check the Bot/name as well as the receiver ID. Older watches, and those
    /// created directly by a Bot, can acquire a scoped local sender on first use.
    pub(crate) fn local_receiver(
        &self,
        id: &str,
        bot: &str,
        name: &str,
        now: i64,
    ) -> Result<Receiver> {
        self.transaction(|tx| {
            let prepared: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM watch_setups WHERE id=?1 AND bot_id=?2 AND name=?3 AND expires_at>?4)",
                params![id, bot, name, now], |r| r.get(0),
            )?;
            if !prepared {
                let NamedBinding { bot: owner, binding, name: event } = named_binding(tx, id)?;
                if owner != bot || event != name {
                    return Err(Error::Invalid("This watch belongs to another Bot or event".into()));
                }
                let active: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM watch_credentials WHERE routine_id=?1)",[id],|r| r.get(0))?;
                if !active {
                    tx.execute(
                        "INSERT INTO watch_credentials(routine_id,bot_id,binding_id,digest) VALUES(?1,?2,?3,?4)",
                        params![id, owner, binding, digest(&random_secret(2))],
                    )?;
                    tx.execute("INSERT INTO disconnected_watches VALUES(?1)", [id])?;
                }
            }
            Self::read_receiver(tx, id, now, Sender::Local)?.ok_or_else(|| Error::Invalid("Watch receiver expired".into()))
        })
    }

    pub(crate) fn receiver(&self, id: &str, now: i64) -> Result<Option<Receiver>> {
        Self::read_receiver(&*self.lock()?, id, now, Sender::Http)
    }

    fn read_receiver(
        conn: &Connection,
        id: &str,
        now: i64,
        sender: Sender,
    ) -> Result<Option<Receiver>> {
        let row = conn
            .query_row(
                "SELECT r.digest,p.revision,p.config,p.signing_key,r.is_draft FROM
            (SELECT digest,0 AS is_draft FROM watch_credentials WHERE routine_id=?1
               AND (?3 OR NOT EXISTS(SELECT 1 FROM disconnected_watches WHERE routine_id=?1)) UNION ALL
             SELECT digest,1 AS is_draft FROM watch_setups WHERE id=?1 AND expires_at>?2 AND digest IS NOT NULL
               AND (?3 OR EXISTS(SELECT 1 FROM watch_profiles WHERE id=?1))) r
             LEFT JOIN watch_profiles p ON p.id=?1",
                params![id, now, matches!(sender, Sender::Local)],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(digest, revision, config, signing_key, is_draft)| {
            Ok(Receiver {
                digest,
                revision,
                signing_key,
                is_draft,
                config: config
                    .map(|json| serde_json::from_str(&json))
                    .transpose()?
                    .unwrap_or_default(),
            })
        })
        .transpose()
    }

    pub(crate) fn configure_receiver(
        &self,
        id: &str,
        config: &WebhookReceiverConfig,
        supplied: Option<String>,
        now: i64,
    ) -> Result<String> {
        let key = receiver_secret(config, supplied)?;
        let signing = matches!(config.auth, ReceiverAuth::HmacSha256 { .. }).then_some(&key);
        self.transaction(|tx| {
            if tx.execute("UPDATE watch_setups SET digest=?2, received_at=NULL WHERE id=?1 AND expires_at>?3",params![id,digest(&key),now])? != 1 {
                return Err(Error::Invalid("Watch setup expired or closed".into()));
            }
            tx.execute("INSERT OR REPLACE INTO watch_profiles(id,revision,config,signing_key) VALUES(?1,?2,?3,?4)",params![id,Uuid::new_v4().to_string(),serde_json::to_string(config)?,signing])?;
            tx.execute("DELETE FROM watch_setup_receipts WHERE setup_id=?1",[id])?;
            tx.execute("DELETE FROM watch_samples WHERE id=?1",[id])?;
            Ok(())
        })?;
        Ok(key)
    }

    pub(crate) fn accept_verified(
        &self,
        receiver: &Receiver,
        key: Option<&str>,
        fingerprint: [u8; 32],
        data: Value,
        sample: WatchSample,
    ) -> Result<Receipt> {
        let id = sample.setup_id.as_str();
        let now = sample.received_at;
        let (result, captured) = self.transaction(|tx| {
            // A client may replace the verification rules while the HTTP body is streaming.
            let revision: Option<String> = tx.query_row(
                "SELECT revision FROM watch_profiles WHERE id=?1", [id], |r| r.get(0),
            ).optional()?;
            if revision != receiver.revision {
                return Ok((Receipt::Unknown, false));
            }
            let draft = receiver.is_draft && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM watch_setups WHERE id=?1 AND expires_at>?2 AND digest=?3)",
                params![id, now, receiver.digest], |r| r.get::<_, bool>(0),
            )?;
            let enabled: Option<bool> = tx.query_row(
                "SELECT b.enabled FROM watch_credentials c JOIN hook_bindings b
                 ON b.bot_id=c.bot_id AND b.id=c.binding_id WHERE c.routine_id=?1 AND c.digest=?2",
                params![id, receiver.digest], |r| r.get(0),
            ).optional()?;
            if !draft && enabled.is_none() {
                return Ok((Receipt::Unknown, false));
            }
            let result = if sample.matched {
                admit(tx, id, &receiver.digest, key, fingerprint, data, now)?
            } else {
                Receipt::Filtered
            };
            let captured = draft && matches!(result, Receipt::Accepted | Receipt::Filtered);
            if captured {
                save_sample(tx, &sample)?;
            } else if let Some(enabled) = enabled {
                let (status, code) = match result {
                    Receipt::Filtered => ("filtered", 200),
                    Receipt::Accepted if !enabled => ("paused", 200),
                    Receipt::Accepted => ("accepted", 200),
                    Receipt::Duplicate => ("duplicate", 200),
                    Receipt::Limited => ("rate_limited", 429),
                    Receipt::Conflict => ("conflict", 409),
                    Receipt::Busy => ("busy", 503),
                    Receipt::Unknown => ("unknown", 404),
                };
                record_receipt(tx, id, now, status, code)?;
            }
            Ok((result, captured))
        })?;
        if captured {
            let _listeners = self.samples.send(Arc::new(sample));
        }
        Ok(result)
    }

    pub(crate) fn sample(&self, id: &str) -> Result<Option<WatchSample>> {
        let json: Option<String> = self
            .lock()?
            .query_row("SELECT sample FROM watch_samples WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(json.map(|json| serde_json::from_str(&json)).transpose()?)
    }
    pub(crate) fn watch_history(&self, id: &str) -> Result<ReceiverHistory> {
        let conn = self.lock()?;
        let config = receiver_config(&conn, id)?;
        let connected = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM watch_credentials WHERE routine_id=?1 AND NOT EXISTS(SELECT 1 FROM disconnected_watches WHERE routine_id=?1))",
            [id],
            |r| r.get(0),
        )?;
        let mut query=conn.prepare("SELECT received_at,status,http_status FROM watch_deliveries WHERE routine_id=?1 ORDER BY id DESC LIMIT 10")?;
        let rows = query
            .query_map([id], |r| {
                Ok(WatchDelivery {
                    received_at: r.get(0)?,
                    status: r.get(1)?,
                    http_status: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(query);
        drop(conn);
        Ok(ReceiverHistory {
            connected,
            secret_source: config.secret_source,
            events: config.events,
            deliveries: rows,
        })
    }
    pub(crate) fn auth_failed(&self, id: &str, now: i64) -> Result<()> {
        self.transaction(|tx|{
            let record:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM watch_credentials WHERE routine_id=?1) AND NOT EXISTS(SELECT 1 FROM watch_deliveries WHERE routine_id=?1 AND status='auth_failed' AND received_at>?2)",params![id,now-60],|r|r.get(0))?;
            if record {record_receipt(tx,id,now,"auth_failed",404)?;}
            Ok(())
        })
    }

    /// Fans out one verified shared Connector webhook delivery to every enabled Bot watch
    /// binding whose Bot enables the Connector and matches `event_name` or `trigger_id`.
    #[expect(
        clippy::too_many_arguments,
        reason = "connector event fan-out passes verified ingress metadata explicitly"
    )]
    pub(crate) fn admit_connector_event(
        &self,
        connector_id: &str,
        trigger_id: &str,
        bot_ids: &[Arc<str>],
        event_name: &str,
        key: Option<&str>,
        fingerprint: [u8; 32],
        data: Value,
        now: i64,
    ) -> Result<Receipt> {
        if bot_ids.is_empty() {
            return Ok(Receipt::Filtered);
        }
        self.transaction(|tx| {
            let dedup_id: Option<Arc<str>> =
                key.map(|k| stable_id("connector-watch", connector_id, k).into());
            if let Some(id) = dedup_id.as_deref()
                && let Some(prior) = replay_receipt(tx, id, &fingerprint)?
            {
                return Ok(prior);
            }
            let mut targets: Vec<(Arc<str>, String)> = Vec::new();
            for bot_id in bot_ids {
                let mut query = tx.prepare_cached(
                    "SELECT id FROM hook_bindings WHERE bot_id=?1 AND enabled=1 \
                     AND json_extract(selector_json,'$.kind')='custom_received' \
                     AND json_extract(selector_json,'$.custom_name') IN (?2,?3) \
                     AND json_extract(action_json,'$.command.action.type')='start'",
                )?;
                let bindings = query
                    .query_map(params![bot_id, event_name, trigger_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(query);
                for binding_id in bindings {
                    targets.push((Arc::clone(bot_id), binding_id));
                }
            }
            let matched_any = !targets.is_empty();
            let mut remaining = targets.len();
            let mut payload_slot = Some(data);
            for (bot_id, binding_id) in targets {
                remaining -= 1;
                let payload = if remaining == 0 {
                    payload_slot.take().unwrap_or(Value::Null)
                } else {
                    payload_slot
                        .as_ref()
                        .cloned() // rules-allow: fan-out across multiple Bots gives each Bot's HookEvent ownership of the payload
                        .unwrap_or(Value::Null)
                };
                let event_id: Arc<str> = match key {
                    Some(k) => stable_id("connector-watch", &binding_id, k).into(),
                    None => format!("connector-watch-{}", Uuid::new_v4()).into(),
                };
                let event = HookEvent {
                    id: event_id,
                    source: HookSource::Bot {
                        bot_id: Arc::clone(&bot_id),
                    },
                    bot_id,
                    cause_id: None,
                    ancestry: Vec::new(),
                    occurred_at: now,
                    data: HookData::CustomReceived {
                        name: event_name.to_owned(),
                        data: payload,
                    },
                };
                record_for_receiver(tx, &event, None, Some(&binding_id), false)?;
            }
            if let Some(id) = dedup_id.as_deref() {
                tx.execute(
                    "INSERT OR IGNORE INTO watch_event_digests(event_id,payload_digest) VALUES(?1,?2)",
                    params![id, fingerprint],
                )?;
            }
            Ok(if matched_any {
                Receipt::Accepted
            } else {
                Receipt::Filtered
            })
        })
    }
}

fn save_sample(tx: &Transaction<'_>, sample: &WatchSample) -> Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO watch_samples VALUES(?1,?2)",
        params![sample.setup_id, serde_json::to_string(sample)?],
    )?;
    Ok(())
}

fn record_receipt(tx: &Transaction<'_>, id: &str, now: i64, status: &str, code: u16) -> Result<()> {
    tx.execute("INSERT INTO watch_deliveries(routine_id,received_at,status,http_status) VALUES(?1,?2,?3,?4)",params![id,now,status,code])?;
    tx.execute("DELETE FROM watch_deliveries WHERE routine_id=?1 AND id < (SELECT id FROM watch_deliveries WHERE routine_id=?1 ORDER BY id DESC LIMIT 1 OFFSET 9)",[id])?;
    Ok(())
}
