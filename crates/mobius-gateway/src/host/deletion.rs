use super::MAX_SESSION_DELETE_ROOTS;
use super::catalog::{load_session_metadata, save_session_metadata};
use super::gateway_host::{GatewayHost, reject_persistent_session};
use super::profile::gateway_session_summaries;
use super::publication::send_warning;
use super::rejection::{
    Rejection, bot_delete_rejection, internal, invalid_bot, session_file_rejection, unknown_session,
};
use super::state::GatewayState;
use crate::{Error, Result};
use chrono::Utc;
use mobius::SessionId;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use uuid::Uuid;

use mobius::backend::checkpoint::SessionSummary;
use mobius::backend::session_files::{SessionFileDeletion, SessionFileSelection};

use crate::wire::{HookData, HookEvent, HookSource};

const SESSION_HOOK_CLOSURES: &str = "session_hook_closures";

// The checkpoint commit and Bot hook journal use separate databases. Retain the
// exact closing facts before deletion so a crash between commits is recoverable.
pub(super) async fn recover_session_hook_closures(state: &GatewayState) -> Result<()> {
    let Some(value) = state
        .checkpoints
        .load_state("gateway", SESSION_HOOK_CLOSURES)
        .await?
    else {
        return Ok(());
    };
    let pending: Vec<HookEvent> = serde_json::from_value(value)?;
    let mut committed = Vec::new();
    for event in pending {
        let HookSource::Session { session_id } = &event.source else {
            return Err(Error::Internal("invalid session closing fact".into()));
        };
        if state
            .checkpoints
            .session_summary(session_id)
            .await?
            .is_none()
        {
            committed.push(event);
        }
    }
    state.bots.close_session_sources(&committed)?;
    state
        .checkpoints
        .save_state("gateway", SESSION_HOOK_CLOSURES, &serde_json::json!([]))
        .await?;
    Ok(())
}

impl GatewayHost {
    pub(super) fn cleanup_session_files(&self, mut deletion: SessionFileDeletion) {
        let events = self.events.clone(); // rules-allow: the spawned cleanup task owns an event sender
        let storage_reads = Arc::clone(&self.storage_reads);
        tokio::spawn(async move {
            let result = deletion.delete().await;
            storage_reads.invalidate();
            if let Err(error) = result {
                send_warning(&events, "session_cleanup", error.to_string().into());
            }
        });
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "remove_session_trees updates the file deletion before cleanup_session_files consumes it"
    )]
    pub(crate) async fn reconcile_pending_bot_deletion(
        &self,
    ) -> std::result::Result<(), Rejection> {
        if !self.bots.has_pending_bot_deletion() {
            return Ok(());
        }
        let _mutation = Arc::clone(&self.session_mutations).write_owned().await;
        let state = self.state.lock().await;
        let Some(intent) = state.bots.pending_bot_deletion().map_err(internal)? else {
            return Ok(());
        };
        let mut deletion = state
            .bots
            .bots()
            .map_err(internal)?
            .iter()
            .any(|bot| *bot.id == *intent.bot_id)
            .then(|| {
                state
                    .bots
                    .prepare_bot_deletion(&intent.bot_id, intent.expected_revision)
                    .map_err(invalid_bot)
            })
            .transpose()?;
        if let Some(deletion) = &mut deletion {
            deletion.release_state_lock();
        }
        let mut file_deletion =
            prepare_session_tree_deletion(&state, &intent.session_ids, SessionFileSelection::All)
                .await?;
        let bot_store = Arc::clone(&state.bots);
        drop(state);

        if let Some(deletion) = deletion {
            bot_store.delete_bot(deletion).map_err(invalid_bot)?;
        }
        bot_store.prepared.remove(&intent.bot_id).await;
        let mut state = self.state.lock().await;
        let file_warning = remove_session_trees(
            &mut state,
            &intent.session_roots,
            &intent.session_ids,
            &mut file_deletion,
            true,
        )
        .await?;
        drop(state);
        self.cleanup_session_files(file_deletion);
        if let Some(warning) = file_warning {
            send_warning(&self.events, "session_cleanup", warning.message);
        }
        bot_store
            .cleanup_bot_deletion_files(&intent)
            .map_err(internal)?;
        bot_store
            .clear_bot_deletion(&intent.bot_id)
            .map_err(internal)
    }

    pub(crate) async fn delete_bot(
        &self,
        id: &str,
        expected_revision: u64,
    ) -> std::result::Result<(Vec<crate::wire::BotRecord>, Vec<SessionId>), Rejection> {
        let _mutation = self.begin_exclusive_mutation().await?;
        let state = self.state.lock().await;
        let bot = state.bots.bot(id).map_err(invalid_bot)?;
        if bot.config.revision != expected_revision {
            return Err(Rejection::new(
                "revision_conflict",
                format!("Bot configuration revision is now {}", bot.config.revision),
            ));
        }
        if bot.built_in {
            return Err(bot_delete_rejection(
                "bot_undeletable",
                "the built-in @mobius Bot cannot be deleted",
            ));
        }
        let (session_roots, session_ids, mut file_deletion) =
            prepare_bot_session_tree_deletion(&state, id).await?;
        let mut deletion = state
            .bots
            .prepare_bot_deletion(id, expected_revision)
            .map_err(invalid_bot)?;
        let bot_store = Arc::clone(&state.bots);
        let intent = bot_store
            .record_bot_deletion(&mut deletion, &session_roots, &session_ids)
            .map_err(invalid_bot)?;
        drop(state);
        bot_store.delete_bot(deletion).map_err(invalid_bot)?;
        bot_store.prepared.remove(id).await;
        let bots = bot_store.bots().map_err(internal)?;
        let mut state = self.state.lock().await;
        let mut cleanup_errors = Vec::new();
        match remove_session_trees(
            &mut state,
            &session_roots,
            &session_ids,
            &mut file_deletion,
            true,
        )
        .await
        {
            Ok(Some(warning)) => cleanup_errors.push(warning.message),
            Ok(None) => {}
            Err(rejection) => return Err(rejection),
        }
        drop(state);
        self.cleanup_session_files(file_deletion);
        bot_store
            .cleanup_bot_deletion_files(&intent)
            .map_err(internal)?;
        bot_store.clear_bot_deletion(id).map_err(invalid_bot)?;
        if !session_ids.is_empty()
            && let Err(rejection) = self.broadcast_sessions().await
        {
            cleanup_errors.push(rejection.message);
        }
        self.broadcast_bots();
        for message in cleanup_errors {
            send_warning(&self.events, "bot_cleanup", message);
        }
        Ok((bots, session_ids))
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "remove_session_trees updates the file deletion before cleanup_session_files consumes it"
    )]
    pub(crate) async fn delete_sessions(
        &self,
        session_ids: &[SessionId],
        selection: SessionFileSelection,
    ) -> std::result::Result<Vec<SessionId>, Rejection> {
        if session_ids.is_empty() || session_ids.len() > MAX_SESSION_DELETE_ROOTS {
            return Err(Rejection::new(
                "invalid_session_selection",
                format!("select between 1 and {MAX_SESSION_DELETE_ROOTS} chats to delete"),
            ));
        }
        let mut seen = HashSet::new();
        let selected = session_ids
            .iter()
            .filter(|session_id| seen.insert(session_id.as_str()))
            .map(SessionId::share)
            .collect::<Vec<_>>();
        let mutation = self.begin_exclusive_mutation().await?;
        let mut state = self.state.lock().await;
        let summaries = gateway_session_summaries(&state.checkpoints)
            .await
            .map_err(internal)?;
        if selected.iter().any(|selected| {
            !summaries
                .iter()
                .any(|session| session.catalog_visible && &session.session_id == selected)
        }) {
            return Err(unknown_session());
        }
        if selection != SessionFileSelection::All {
            let mut deletion = prepare_session_tree_deletion(&state, &selected, selection).await?;
            drop(state);
            drop(mutation);
            let result = deletion.delete().await;
            self.invalidate_storage_usage();
            result.map_err(session_file_rejection)?;
            return Ok(selected);
        }
        for summary in &summaries {
            if selected.iter().any(|id| **id == *summary.session_id) {
                reject_persistent_session(summary)?;
            }
        }
        let selected_set = selected
            .iter()
            .map(SessionId::as_str)
            .collect::<HashSet<_>>();
        let parents = summaries
            .iter()
            .map(|session| {
                (
                    session.session_id.as_ref(),
                    session.parent_session_id.as_deref(),
                )
            })
            .collect::<HashMap<_, _>>();
        let roots = selected
            .iter()
            .filter(|session_id| {
                let mut ancestor = parents.get(session_id.as_str()).copied().flatten();
                let mut visited = HashSet::new();
                while let Some(parent) = ancestor {
                    if !visited.insert(parent) {
                        break;
                    }
                    if selected_set.contains(parent) {
                        return false;
                    }
                    ancestor = parents.get(parent).copied().flatten();
                }
                true
            })
            .cloned() // rules-allow: the selection stays borrowed by the ancestor lookup
            .collect::<Vec<_>>();
        let deleted = session_tree_ids(&roots, &summaries);
        let mut file_deletion =
            prepare_session_tree_deletion(&state, &deleted, SessionFileSelection::All).await?;
        let cleanup =
            remove_session_trees(&mut state, &roots, &deleted, &mut file_deletion, false).await?;
        drop(state);
        self.cleanup_session_files(file_deletion);
        if let Some(rejection) = cleanup {
            send_warning(&self.events, "session_cleanup", rejection.message);
        }
        if let Err(rejection) = self.broadcast_sessions().await {
            send_warning(&self.events, "session_catalog", rejection.message);
        }
        Ok(deleted)
    }
}

fn bot_session_trees(
    bot_id: &str,
    summaries: &[SessionSummary],
) -> (Vec<SessionId>, Vec<SessionId>) {
    let owned = summaries
        .iter()
        .filter(|session| *session.session_context.owner_id == *bot_id)
        .map(|session| session.session_id.as_ref())
        .collect::<HashSet<_>>();
    let roots = summaries
        .iter()
        .filter(|session| {
            owned.contains(session.session_id.as_ref())
                && session
                    .parent_session_id
                    .as_ref()
                    .is_none_or(|parent| !owned.contains(parent.as_str()))
        })
        .map(|session| session.session_id.share())
        .collect::<Vec<_>>();
    let ids = session_tree_ids(&roots, summaries);
    (roots, ids)
}

pub(super) async fn prepare_bot_session_tree_deletion(
    state: &GatewayState,
    bot_id: &str,
) -> std::result::Result<(Vec<SessionId>, Vec<SessionId>, SessionFileDeletion), Rejection> {
    if state
        .starting_sessions()?
        .values()
        .any(|starting_bot| starting_bot == bot_id)
    {
        return Err(Rejection::new(
            "agent_busy",
            "wait for this Bot's chat to finish starting before deleting it",
        ));
    }
    let summaries = gateway_session_summaries(&state.checkpoints)
        .await
        .map_err(internal)?;
    let (_, session_ids) = bot_session_trees(bot_id, &summaries);
    let file_deletion =
        prepare_session_tree_deletion(state, &session_ids, SessionFileSelection::All).await?;
    let summaries = gateway_session_summaries(&state.checkpoints)
        .await
        .map_err(internal)?;
    let (session_roots, session_ids) = bot_session_trees(bot_id, &summaries);
    Ok((session_roots, session_ids, file_deletion))
}

/// Descendants precede their root. Keep the original catalog sweep order for deletion hooks.
pub(super) fn session_tree_ids(
    roots: &[SessionId],
    summaries: &[SessionSummary],
) -> Vec<SessionId> {
    if roots.is_empty() || summaries.is_empty() {
        return Vec::new();
    }
    let mut remaining: HashSet<_> = summaries
        .iter()
        .map(|session| &session.session_id)
        .collect();
    let mut children = HashMap::<_, Vec<_>>::new();
    for (row, session) in summaries.iter().enumerate() {
        if let Some(parent) = &session.parent_session_id {
            children
                .entry(parent)
                .or_default()
                .push((row, &session.session_id));
        }
    }
    let mut ordered = Vec::new();
    let mut pending = Vec::new();
    let mut descendants = Vec::new();
    for root in roots {
        if !remaining.remove(root) {
            continue;
        }
        pending.push((root, 0, 0));
        while let Some((parent, pass, parent_row)) = pending.pop() {
            for &(row, child) in children.get(parent).into_iter().flatten() {
                if remaining.remove(child) {
                    // A child earlier in the catalog was discovered on the following sweep.
                    let pass = pass + usize::from(row < parent_row);
                    descendants.push((pass, row, child));
                    pending.push((child, pass, row));
                }
            }
        }
        descendants.sort_unstable_by_key(|&(pass, row, _)| std::cmp::Reverse((pass, row)));
        ordered.extend(descendants.drain(..).map(|(_, _, id)| id.share()));
        ordered.push(root.share());
    }
    ordered
}

pub(super) async fn prepare_session_tree_deletion(
    state: &GatewayState,
    session_ids: &[SessionId],
    selection: SessionFileSelection,
) -> std::result::Result<SessionFileDeletion, Rejection> {
    let all = selection == SessionFileSelection::All;
    if matches!(selection, SessionFileSelection::Ids(_)) || session_ids.is_empty() {
        return state
            .session_files
            .prepare_delete_sessions(session_ids, selection)
            .await
            .map_err(session_file_rejection);
    }
    if state
        .starting_sessions()?
        .keys()
        .any(|starting| session_ids.contains(starting))
    {
        return Err(Rejection::new(
            "agent_busy",
            "wait for this chat to finish starting before deleting it",
        ));
    }
    let residents = session_ids
        .iter()
        .filter_map(|id| state.sessions.get(id))
        .collect::<Vec<_>>();
    for host in &residents {
        match host.provider_cutover_status().await {
            Ok(status) if status.idle => {}
            Ok(_) => {
                return Err(Rejection::new(
                    "agent_busy",
                    "finish or interrupt the active turn before deleting this chat",
                ));
            }
            Err(rejection) if rejection.code == "gateway_stopped" => {}
            Err(rejection) => return Err(rejection),
        }
    }
    let file_deletion = state
        .session_files
        .prepare_delete_sessions(session_ids, selection)
        .await
        .map_err(session_file_rejection)?;
    for host in residents.into_iter().filter(|_| all) {
        if !host.stop_if_idle().await {
            return Err(Rejection::new(
                "agent_busy",
                "finish or interrupt the active turn before deleting this chat",
            ));
        }
    }
    Ok(file_deletion)
}

pub(super) async fn remove_session_trees(
    state: &mut GatewayState,
    roots: &[SessionId],
    session_ids: &[SessionId],
    file_deletion: &mut SessionFileDeletion,
    missing_roots_are_deleted: bool,
) -> std::result::Result<Option<Rejection>, Rejection> {
    if session_ids.is_empty() {
        return Ok(None);
    }
    recover_session_hook_closures(state)
        .await
        .map_err(internal)?;
    let mut root_status: HashMap<_, _> = roots
        .iter()
        .filter(|_| missing_roots_are_deleted)
        .map(|id| (id, None))
        .collect();
    let mut closures = Vec::new();
    for session_id in session_ids {
        let summary = state
            .checkpoints
            .session_summary(session_id)
            .await
            .map_err(internal)?;
        if let Some(exists) = root_status.get_mut(session_id) {
            *exists = Some(summary.is_some());
        }
        if let Some(summary) = summary {
            closures.push(HookEvent {
                id: format!("deleted-{session_id}-{}", Uuid::new_v4()).into(),
                bot_id: summary.session_context.owner_id,
                source: HookSource::Session {
                    session_id: session_id.share(),
                },
                data: HookData::SessionDeleted {
                    session_id: session_id.share(),
                },
                occurred_at: Utc::now().timestamp(),
                cause_id: None,
                ancestry: Vec::new(),
            });
        }
    }
    let mut existing = Vec::new();
    let roots = if missing_roots_are_deleted {
        for root in roots {
            let exists = match root_status.get(root).copied().flatten() {
                Some(exists) => exists,
                None => state
                    .checkpoints
                    .session_summary(root)
                    .await
                    .map_err(internal)?
                    .is_some(),
            };
            if exists {
                existing.push(root.share());
            }
        }
        &existing
    } else {
        roots
    };
    state
        .checkpoints
        .save_state(
            "gateway",
            SESSION_HOOK_CLOSURES,
            &serde_json::to_value(&closures).map_err(internal)?,
        )
        .await
        .map_err(internal)?;
    let mut cleanup_errors =
        cleanup_session_worktrees(state.checkpoints.as_ref(), session_ids).await;
    if !state
        .checkpoints
        .delete_sessions(roots)
        .await
        .map_err(internal)?
    {
        return Err(unknown_session());
    }
    recover_session_hook_closures(state)
        .await
        .map_err(internal)?;

    for id in session_ids {
        state.sessions.remove(id);
    }
    if let Err(error) = file_deletion.stage().await {
        cleanup_errors.push(error.to_string());
    }
    let _catalog = state.catalog_lock.lock().await;
    match load_session_metadata(&state.checkpoints).await {
        Ok(mut metadata) => {
            for id in session_ids {
                metadata.remove(id);
            }
            if let Err(error) = save_session_metadata(&state.checkpoints, &metadata).await {
                cleanup_errors.push(error.to_string());
            }
        }
        Err(error) => cleanup_errors.push(error.to_string()),
    }
    let mut catalog = state.activities.lock().await;
    catalog
        .activities
        .retain(|id, _| !session_ids.iter().any(|deleted| **deleted == **id));
    catalog
        .approvals
        .retain(|id, _| !session_ids.iter().any(|deleted| **deleted == **id));
    catalog.snapshot = None;
    catalog.revision = catalog.revision.wrapping_add(1);
    drop(catalog);
    Ok((!cleanup_errors.is_empty()).then(|| internal(cleanup_errors.join("; "))))
}

async fn cleanup_session_worktrees(
    checkpoints: &dyn mobius::backend::checkpoint::CheckpointStore,
    session_ids: &[SessionId],
) -> Vec<String> {
    match mobius::middleware::subagents::cleanup_worktrees(checkpoints, session_ids).await {
        Ok(()) => Vec::new(),
        Err(error) => vec![error.to_string()],
    }
}
