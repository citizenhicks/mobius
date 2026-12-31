use super::gateway_host::GatewayHost;
use super::publication::finish_publication;
use super::rejection::{Rejection, internal, invalid_config};
use super::state::{GatewayState, gateway_ready_after_unlock};

use crate::Error;
use crate::auth::digest;
use crate::bots::watches::Receiver;
use crate::config::{ConfigStore, GatewayConfig};
use crate::harness::mobius::extensions::credentials::{StoredOauthToken, copy_record};
use crate::harness::mobius::extensions::{ExtensionStore, mcp, oauth};
use crate::wire::{ConnectorAuthSpec, ConnectorSpec, ExtensionKind, ReadyPayload, ReceiverAuth};
use chrono::Utc;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Outcome of `GatewayHost::connect_extension`.
pub(crate) enum ConnectExtensionOutcome {
    /// Credentials saved immediately (Bearer, webhook secret, or reused shared OAuth group).
    Ready(Arc<ReadyPayload>),
    /// OAuth 2.1 flow started; client should open `auth_url`.
    OauthStarted {
        id: Arc<str>,
        auth_url: String,
        state: String,
        local_callback: bool,
    },
}

/// Parameters for `GatewayHost::connect_extension`.
pub(crate) struct ConnectExtensionRequest {
    pub(crate) id: Arc<str>,
    pub(crate) secret: Option<String>,
    pub(crate) client_id: Option<String>,
    pub(crate) client_secret: Option<String>,
    pub(crate) redirect_uri: Option<String>,
    pub(crate) webhook_secret: Option<String>,
    pub(crate) public_base_url: Option<String>,
}

/// Parameters for `GatewayHost::complete_extension_auth`.
pub(crate) struct CompleteExtensionAuthRequest {
    pub(crate) id: Arc<str>,
    pub(crate) state: String,
    pub(crate) code: Option<String>,
    pub(crate) access_token: Option<String>,
    pub(crate) refresh_token: Option<String>,
    pub(crate) expires_in_seconds: Option<u64>,
    pub(crate) public_base_url: Option<String>,
}

impl GatewayHost {
    pub(crate) async fn install_connector(
        &self,
        spec: ConnectorSpec,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let (mutation, store, credentials) = {
            let state = self.state.lock().await;
            (
                Arc::clone(&state.extension_mutations),
                state.store.clone(), // rules-allow: lock_owned and staging run after the state lock is released
                Arc::clone(&state.connector_credentials),
            )
        };
        let _extension_mutation = mutation.lock_owned().await;
        let mut staged = ExtensionStore::new(&store)
            .stage_connector(spec)
            .map_err(invalid_config)?;
        // If no auth is required (or shared auth_group is already connected), discover MCP tools right away.
        if let Some(mcp_url) = staged.installed.mcp_url.as_deref() {
            let key = staged.installed.auth_key(&staged.id);
            let token = oauth::resolve_api_token(&credentials, key, false)
                .await
                .ok()
                .flatten();
            let can_probe =
                matches!(*staged.installed.auth, ConnectorAuthSpec::None) || token.is_some();
            if can_probe
                && let Ok(tools) = mcp::list_tools(
                    mcp_url,
                    &staged.installed.name,
                    &staged.installed.auth,
                    token.as_deref(),
                )
                .await
            {
                staged.installed.discovered_tools = tools.into();
            }
        }
        let staged_digest = Arc::clone(&staged.installed.digest);
        let snapshot_created = staged.snapshot_created;
        let id = Arc::clone(&staged.id);
        let result = self
            .mutate_extension(&id, |next, _| {
                if let Some(current) = next.installed_extensions.get_mut(&staged.id) {
                    current.replace_snapshot(staged.installed);
                } else {
                    next.installed_extensions
                        .insert(staged.id, staged.installed);
                }
                Ok(())
            })
            .await;
        if result.is_err() {
            self.discard_unreferenced_snapshot(&store, &staged_digest, snapshot_created)
                .await;
        }
        result
    }

    pub(crate) async fn connect_extension(
        &self,
        request: ConnectExtensionRequest,
    ) -> std::result::Result<ConnectExtensionOutcome, Rejection> {
        let (mutation, credentials, pending_oauth, installed) = {
            let state = self.state.lock().await;
            let config = state.config()?;
            let installed = config
                .installed_extensions
                .get(&*request.id)
                .cloned() // rules-allow: async network auth runs after unlocking gateway state
                .ok_or_else(|| unknown_extension(&request.id))?;
            drop(config);
            (
                Arc::clone(&state.extension_mutations),
                Arc::clone(&state.connector_credentials),
                Arc::clone(&state.pending_connector_oauth),
                installed,
            )
        };
        let _extension_mutation = mutation.lock_owned().await;

        if let Some(webhook_secret) = request
            .webhook_secret
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let secret: Arc<str> = webhook_secret.into();
            credentials
                .update(&request.id, |existing| {
                    let mut next = copy_record(existing);
                    next.webhook_secret = Some(Arc::clone(&secret));
                    Ok(Some(next))
                })
                .map_err(invalid_config)?;
            if request.secret.is_none()
                && !matches!(*installed.auth, ConnectorAuthSpec::Oauth2 { .. })
            {
                let ready = self.invalidate_connector_and_publish(&request.id).await?;
                return Ok(ConnectExtensionOutcome::Ready(ready));
            }
        }

        let auth_key = installed.auth_key(&request.id).to_owned();
        match &*installed.auth {
            ConnectorAuthSpec::None => {
                let ready = self
                    .finish_connector_activation(
                        &request.id,
                        &installed,
                        &credentials,
                        None,
                        request.public_base_url.as_deref(),
                    )
                    .await?;
                Ok(ConnectExtensionOutcome::Ready(ready))
            }
            ConnectorAuthSpec::Bearer { .. } => {
                let secret = request
                    .secret
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        invalid_config(Error::Invalid("enter a token to connect".into()))
                    })?;
                let stored_token: Arc<str> = secret.into();
                credentials
                    .update(&auth_key, |existing| {
                        let mut next = copy_record(existing);
                        next.bearer_token = Some(Arc::clone(&stored_token));
                        Ok(Some(next))
                    })
                    .map_err(invalid_config)?;
                let ready = self
                    .finish_connector_activation(
                        &request.id,
                        &installed,
                        &credentials,
                        Some(&stored_token),
                        request.public_base_url.as_deref(),
                    )
                    .await?;
                Ok(ConnectExtensionOutcome::Ready(ready))
            }
            ConnectorAuthSpec::Oauth2 { scopes, .. } => {
                let existing = credentials.get(&auth_key).map_err(internal)?;
                // Reuse an existing shared OAuth group token when it already satisfies all scopes.
                if request.client_id.is_none()
                    && credentials.has_api_auth(&auth_key, scopes).unwrap_or(false)
                    && let Ok(Some(token)) =
                        oauth::resolve_api_token(&credentials, &auth_key, false).await
                {
                    let ready = self
                        .finish_connector_activation(
                            &request.id,
                            &installed,
                            &credentials,
                            Some(&token),
                            request.public_base_url.as_deref(),
                        )
                        .await?;
                    return Ok(ConnectExtensionOutcome::Ready(ready));
                }
                let started = oauth::start(
                    &request.id,
                    installed.mcp_url.as_deref(),
                    &installed.auth,
                    existing.as_deref(),
                    request.client_id.as_deref(),
                    request.client_secret.as_deref(),
                    request.redirect_uri.as_deref(),
                )
                .await
                .map_err(invalid_config)?;
                let local_callback = started.local_listener.is_some();
                let state_key = started.state.clone(); // rules-allow: map key and returned frame each own the OAuth state token
                {
                    let mut map = pending_oauth
                        .lock()
                        .map_err(|_poisoned| internal("pending OAuth lock poisoned"))?;
                    let cutoff = Utc::now().timestamp() - 600;
                    map.retain(|_, pending| pending.created_at > cutoff);
                    map.insert(state_key, started.pending);
                }
                if let Some(listener) = started.local_listener {
                    let host = self.share();
                    let id = Arc::clone(&request.id);
                    let expected = started.state.clone(); // rules-allow: background callback task owns the expected state string
                    let public_base_url = request.public_base_url;
                    tokio::spawn(async move {
                        match oauth::wait_local_callback(listener, &expected).await {
                            Ok(code) => {
                                if let Err(error) = host
                                    .complete_extension_auth(CompleteExtensionAuthRequest {
                                        id,
                                        state: expected,
                                        code: Some(code),
                                        access_token: None,
                                        refresh_token: None,
                                        expires_in_seconds: None,
                                        public_base_url,
                                    })
                                    .await
                                {
                                    tracing::warn!(code = error.code, message = %error.message, "local OAuth completion failed");
                                }
                            }
                            Err(error) => {
                                tracing::warn!(%error, "local OAuth callback did not complete");
                            }
                        }
                    });
                }
                Ok(ConnectExtensionOutcome::OauthStarted {
                    id: request.id,
                    auth_url: started.auth_url,
                    state: started.state,
                    local_callback,
                })
            }
        }
    }

    pub(crate) async fn complete_extension_auth(
        &self,
        request: CompleteExtensionAuthRequest,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let (mutation, credentials, pending, installed) = {
            let state = self.state.lock().await;
            let pending = state
                .pending_connector_oauth
                .lock()
                .map_err(|_poisoned| internal("pending OAuth lock poisoned"))?
                .remove(&request.state)
                .ok_or_else(|| {
                    invalid_config(Error::Invalid(
                        "OAuth sign-in state expired or unknown".into(),
                    ))
                })?;
            if pending.connector_id != request.id {
                return Err(invalid_config(Error::Invalid(
                    "OAuth callback does not match this connector".into(),
                )));
            }
            let config = state.config()?;
            let installed = config
                .installed_extensions
                .get(&*request.id)
                .cloned() // rules-allow: token exchange runs after releasing gateway state lock
                .ok_or_else(|| unknown_extension(&request.id))?;
            drop(config);
            (
                Arc::clone(&state.extension_mutations),
                Arc::clone(&state.connector_credentials),
                pending,
                installed,
            )
        };
        let _extension_mutation = mutation.lock_owned().await;

        let token = if let Some(code) = request
            .code
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            oauth::exchange_code(&pending, code)
                .await
                .map_err(invalid_config)?
        } else if let Some(access) = request
            .access_token
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let expires_at = request
                .expires_in_seconds
                .and_then(|s| i64::try_from(s).ok())
                .map(|s| Utc::now().timestamp().saturating_add(s));
            let mut scopes = BTreeSet::new();
            for scope in &pending.requested_scopes {
                scopes.insert(scope.to_owned());
            }
            StoredOauthToken {
                access_token: access.into(),
                refresh_token: request
                    .refresh_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(Into::into),
                expires_at,
                scopes,
            }
        } else {
            return Err(invalid_config(Error::Invalid(
                "OAuth completion requires an authorization code or access token".into(),
            )));
        };

        let access = Arc::clone(&token.access_token);
        let stored_token = Arc::new(token);
        let stored_client = Arc::clone(&pending.client);
        credentials
            .update(&pending.auth_key, |existing| {
                let mut next = copy_record(existing);
                next.oauth_client = Some(Arc::clone(&stored_client));
                next.oauth = Some(Arc::clone(&stored_token));
                Ok(Some(next))
            })
            .map_err(invalid_config)?;

        self.finish_connector_activation(
            &request.id,
            &installed,
            &credentials,
            Some(&access),
            request.public_base_url.as_deref(),
        )
        .await
    }

    pub(crate) async fn disconnect_extension(
        &self,
        id: Arc<str>,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let (mutation, credentials, installed) = {
            let state = self.state.lock().await;
            let config = state.config()?;
            let installed = config
                .installed_extensions
                .get(&*id)
                .cloned() // rules-allow: best-effort webhook cleanup runs after releasing state lock
                .ok_or_else(|| unknown_extension(&id))?;
            drop(config);
            (
                Arc::clone(&state.extension_mutations),
                Arc::clone(&state.connector_credentials),
                installed,
            )
        };
        let _extension_mutation = mutation.lock_owned().await;

        let auth_key = installed.auth_key(&id).to_owned();
        if let Some(provision) = installed.webhook_provision.as_ref()
            && let Ok(Some(record)) = credentials.get(&id)
            && let Some(remote_id) = record.remote_webhook_id.as_deref()
            && let Ok(Some(token)) = oauth::resolve_api_token(&credentials, &auth_key, false).await
        {
            oauth::deprovision_webhook(provision, &token, remote_id).await;
        }
        drop(credentials.remove(&id));
        if auth_key != *id {
            drop(credentials.remove(&auth_key));
        }
        self.mutate_extension(&id, |next, _| {
            for (entry_id, entry) in &mut next.installed_extensions {
                if *entry_id == id || entry.auth_key(entry_id) == auth_key {
                    entry.discovered_tools = Arc::from([]);
                }
            }
            Ok(())
        })
        .await
    }

    /// Resolves a shared Connector webhook receiver by its `webhook_id` for HTTP ingress.
    pub(crate) async fn connector_receiver(
        &self,
        webhook_id: &str,
    ) -> Option<(Arc<str>, Arc<str>, Receiver)> {
        let (id, trigger_id, receiver_config, credentials) = {
            let state = self.state.lock().await;
            let config = state.config.lock().ok()?;
            let (id, installed) = config
                .installed_extensions
                .iter()
                .find(|(_, entry)| entry.webhook_id.as_deref() == Some(webhook_id))?;
            let trigger = installed.trigger.as_ref()?;
            let receiver_config = trigger.config.as_ref()?.clone(); // rules-allow: HTTP ingress owns a Receiver snapshot outside the gateway config lock
            let id = Arc::clone(id);
            let trigger_id = Arc::from(trigger.id.as_str());
            drop(config);
            (
                id,
                trigger_id,
                receiver_config,
                Arc::clone(&state.connector_credentials),
            )
        };
        let record = credentials.get(&id).ok()??;
        let secret = record.webhook_secret.as_deref()?;
        let signing_key = matches!(receiver_config.auth, ReceiverAuth::HmacSha256 { .. })
            .then(|| secret.to_owned());
        Some((
            id,
            trigger_id,
            Receiver {
                digest: digest(secret),
                revision: Some(webhook_id.to_owned()),
                config: receiver_config,
                signing_key,
                is_draft: false,
            },
        ))
    }

    async fn finish_connector_activation(
        &self,
        id: &Arc<str>,
        installed: &crate::harness::mobius::extensions::InstalledExtension,
        credentials: &crate::harness::mobius::extensions::credentials::ConnectorCredentialStore,
        token: Option<&str>,
        public_base_url: Option<&str>,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let tools = if let Some(mcp_url) = installed.mcp_url.as_deref() {
            mcp::list_tools(mcp_url, &installed.name, &installed.auth, token)
                .await
                .map_err(invalid_config)?
        } else {
            Vec::new()
        };
        // Auto-provision webhook when the gateway is HTTPS-reachable and the connector declares it.
        if let (Some(provision), Some(webhook_id), Some(base_url), Some(bearer)) = (
            installed.webhook_provision.as_ref(),
            installed.webhook_id.as_deref(),
            public_base_url,
            token,
        ) && !credentials.has_webhook_secret(id).unwrap_or(false)
        {
            let webhook_url = format!("{}/hooks/{webhook_id}", base_url.trim_end_matches('/'));
            let events = installed
                .trigger
                .as_ref()
                .map_or(&[][..], |preset| preset.suggested_events.as_slice());
            match oauth::provision_webhook(provision, bearer, &webhook_url, events).await {
                Ok((remote_id, secret)) => {
                    if let Err(error) = credentials.update(id, |existing| {
                        let mut next = copy_record(existing);
                        next.remote_webhook_id = Some(Arc::clone(&remote_id));
                        next.webhook_secret = Some(Arc::clone(&secret));
                        Ok(Some(next))
                    }) {
                        tracing::warn!(%error, connector = %id, "failed to save provisioned webhook secret");
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, connector = %id, "automatic webhook provisioning failed; connector tools remain active");
                }
            }
        }
        let tools: Arc<[mcp::DiscoveredMcpTool]> = tools.into();
        self.mutate_extension(id, |next, _| {
            if let Some(current) = next.installed_extensions.get_mut(id) {
                current.discovered_tools = Arc::clone(&tools);
            }
            Ok(())
        })
        .await
    }

    async fn invalidate_connector_and_publish(
        &self,
        id: &str,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let state = self.state.lock().await;
        state
            .bots
            .prepared
            .invalidate(|prepared| Ok(prepared.uses_extension(id)))
            .await?;
        self.publish_ready_after_unlock(state).await
    }

    pub(crate) async fn install_extension(
        &self,
        source: String,
        reference: Option<String>,
        subdirectory: Option<String>,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let (mutation, store) = {
            let state = self.state.lock().await;
            (Arc::clone(&state.extension_mutations), state.store.clone()) // rules-allow: lock_owned and staging run after the state lock is released
        };
        let _extension_mutation = mutation.lock_owned().await;
        let staged = ExtensionStore::new(&store)
            .stage(&source, reference.as_deref(), subdirectory.as_deref())
            .await
            .map_err(invalid_config)?;
        let staged_digest = Arc::clone(&staged.installed.digest);
        let snapshot_created = staged.snapshot_created;
        let id = Arc::clone(&staged.id);
        let result = self
            .mutate_extension(&id, |next, _| {
                if let Some(current) = next.installed_extensions.get_mut(&staged.id) {
                    if !staged.authenticated || current.source != staged.installed.source {
                        return Err(invalid_config(Error::Invalid(format!(
                            "extension `{id}` is already installed"
                        ))));
                    }
                    // Re-entering the same source with fresh credentials updates a private
                    // repository without persisting a password or changing its provenance.
                    current.replace_snapshot(staged.installed);
                } else {
                    next.installed_extensions
                        .insert(staged.id, staged.installed);
                }
                Ok(())
            })
            .await;
        if result.is_err() {
            self.discard_unreferenced_snapshot(&store, &staged_digest, snapshot_created)
                .await;
        }
        result
    }

    pub(crate) async fn update_extension(
        &self,
        id: Arc<str>,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let (mutation, store) = {
            let state = self.state.lock().await;
            (Arc::clone(&state.extension_mutations), state.store.clone()) // rules-allow: lock_owned and staging run after the state lock is released
        };
        let _extension_mutation = mutation.lock_owned().await;
        let (installed, credentials) = {
            let state = self.state.lock().await;
            let config = state.config()?;
            let installed = config
                .installed_extensions
                .get(&*id)
                // Asynchronous staging retains the original installation for concurrent-change validation.
                .cloned() // rules-allow: the original installation validates concurrent changes after staging
                .ok_or_else(|| unknown_extension(&id))?;
            drop(config);
            (installed, Arc::clone(&state.connector_credentials))
        };
        if installed.kind == ExtensionKind::Connector {
            let auth_key = installed.auth_key(&id);
            let token = oauth::resolve_api_token(&credentials, auth_key, false)
                .await
                .map_err(invalid_config)?;
            return self
                .finish_connector_activation(&id, &installed, &credentials, token.as_deref(), None)
                .await;
        }
        let Some(source) = installed.source.as_ref() else {
            return Err(invalid_config(Error::Invalid(
                "extension has no Git source to update".into(),
            )));
        };
        let staged = ExtensionStore::new(&store)
            .stage(
                &source.url,
                source.reference.as_deref(),
                source.subdirectory.as_deref(),
            )
            .await
            .map_err(invalid_config)?;
        if staged.id != id || staged.installed.kind != installed.kind {
            self.discard_unreferenced_snapshot(
                &store,
                &staged.installed.digest,
                staged.snapshot_created,
            )
            .await;
            return Err(invalid_config(Error::Invalid(
                "an extension update cannot change package identity".into(),
            )));
        }
        let staged_digest = Arc::clone(&staged.installed.digest);
        let snapshot_created = staged.snapshot_created;
        let result = self
            .mutate_extension(&id, |next, _| {
                let current = next
                    .installed_extensions
                    .get_mut(&*id)
                    .filter(|entry| **entry == installed)
                    .ok_or_else(|| {
                        Rejection::new(
                            "extension_changed",
                            format!("extension `{id}` changed while its update was prepared"),
                        )
                    })?;
                current.replace_snapshot(staged.installed);
                Ok(())
            })
            .await;
        if result.is_err() {
            self.discard_unreferenced_snapshot(&store, &staged_digest, snapshot_created)
                .await;
        }
        result
    }

    pub(crate) async fn uninstall_extension(
        &self,
        id: Arc<str>,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let (mutation, credentials) = {
            let state = self.state.lock().await;
            (
                Arc::clone(&state.extension_mutations),
                Arc::clone(&state.connector_credentials),
            )
        };
        let _extension_mutation = mutation.lock_owned().await;
        let ready = self.mutate_extension(&id, |next, state| {
            let selected_by = state
                .bots
                .bots()
                .map_err(internal)?
                .into_iter()
                .find(|bot| {
                    bot.config
                        .config
                        .mobius()
                        .is_some_and(|composition| composition.extensions.contains(&*id))
                })
                .map(|bot| format!("Bot @{}", bot.handle));
            let selected_by = selected_by.or_else(|| {
                next.bot_defaults.as_ref()
                    .filter(|agent| agent.config.extensions.contains(&*id))
                    .map(|_| "the default Bot template".to_owned())
            });
            if let Some(selected_by) = selected_by {
                let message = format!("extension `{id}` is selected by {selected_by}; remove it from that profile first");
                return Err(Rejection::new("extension_in_use", message));
            }
            next.installed_extensions.remove(&*id).ok_or_else(|| unknown_extension(&id))?;
            Ok(())
        }).await?;
        drop(credentials.remove(&id));
        Ok(ready)
    }

    pub(crate) async fn set_extension_hooks_trusted(
        &self,
        id: Arc<str>,
        expected_digest: Arc<str>,
        trusted: bool,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let mutation = {
            let state = self.state.lock().await;
            Arc::clone(&state.extension_mutations)
        };
        let _extension_mutation = mutation.lock_owned().await;
        self.mutate_extension(&id, |next, _| {
            let installed = next
                .installed_extensions
                .get_mut(&*id)
                .ok_or_else(|| unknown_extension(&id))?;
            if installed.digest != expected_digest {
                return Err(Rejection::new(
                    "extension_changed",
                    format!("extension `{id}` changed before its hook trust changed"),
                ));
            }
            if installed.hooks.is_empty() {
                return Err(invalid_config(Error::Invalid(format!(
                    "extension `{id}` has no executable hooks"
                ))));
            }
            installed.trusted_hook_digest = trusted.then(|| Arc::clone(&installed.digest));
            Ok(())
        })
        .await
    }

    fn commit_extensions(
        state: &GatewayState,
        next: GatewayConfig,
    ) -> std::result::Result<Option<crate::publication::Outcome>, Rejection> {
        let mut current = state.config()?;
        if *current == next {
            return Ok(None);
        }
        let next = next.validated().map_err(invalid_config)?;
        let publication =
            crate::publication::Outcome::applied(state.store.save(&next)).map_err(internal)?;
        *current = next.into_inner();
        drop(current);
        Ok(Some(publication))
    }

    async fn mutate_extension(
        &self,
        id: &str,
        edit: impl FnOnce(&mut GatewayConfig, &GatewayState) -> std::result::Result<(), Rejection>,
    ) -> std::result::Result<Arc<ReadyPayload>, Rejection> {
        let _sessions_guard = self.begin_exclusive_mutation().await?;
        let state = self.state.lock().await;
        let mut next = state.config()?.clone(); // rules-allow: validate and save a candidate before replacing live configuration
        edit(&mut next, &state)?;
        let Some(publication) = Self::commit_extensions(&state, next)? else {
            return gateway_ready_after_unlock(state).await;
        };
        let ready = match state
            .bots
            .prepared
            .invalidate(|prepared| Ok(prepared.uses_extension(id)))
            .await
        {
            Ok(()) => self.publish_ready_after_unlock(state).await,
            Err(error) => {
                drop(state);
                Err(error)
            }
        };
        finish_publication(publication.confirm(), ready)
    }

    async fn discard_unreferenced_snapshot(
        &self,
        store: &ConfigStore,
        digest: &str,
        created: bool,
    ) {
        if !created {
            return;
        }
        let referenced = {
            let state = self.state.lock().await;
            state.config.lock().map_or(true, |config| {
                config
                    .installed_extensions
                    .values()
                    .any(|extension| *extension.digest == *digest)
            })
        };
        if !referenced && let Err(error) = ExtensionStore::new(store).remove_snapshot(digest) {
            tracing::warn!(%error, "failed to remove an unreferenced extension snapshot");
        }
    }
}

fn unknown_extension(id: &str) -> Rejection {
    Rejection::new(
        "unknown_extension",
        format!("extension `{id}` is not installed"),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::harness::mobius::extensions::{ExtensionSource, InstalledExtension};
    use crate::wire::{AgentComposition, ExtensionHookRecord, ExtensionKind, ServerMessage};

    const EXTENSION_ID: &str = "plugin:fixture";

    async fn gateway_with_selected_extension() -> (tempfile::TempDir, GatewayHost) {
        let root = tempfile::tempdir().expect("root");
        let listen = "127.0.0.1:8741".parse().expect("listen address");
        let (store, config) =
            ConfigStore::initialize(root.path().join("state"), listen, None).expect("config");
        let config = config
            .registering_provider(
                AgentComposition::default().provider,
                "Test".into(),
                Default::default(),
                Vec::new(),
                Vec::new(),
            )
            .expect("provider");
        let mut bot_config = config
            .bot_defaults
            .as_ref()
            .expect("Bot defaults")
            .config
            .clone();
        bot_config.extensions.insert(EXTENSION_ID.into());
        let gateway = crate::host::tests::start_test_gateway(store, config).await;
        {
            let state = gateway.state.lock().await;
            state
                .config
                .lock()
                .expect("gateway config")
                .installed_extensions
                .insert(EXTENSION_ID.into(), installed_extension());
            state
                .bots
                .create_bot("fixture", "Fixture", bot_config.into())
                .expect("Bot");
        }
        (root, gateway)
    }

    fn installed_extension() -> InstalledExtension {
        InstalledExtension {
            kind: ExtensionKind::Plugin,
            name: "fixture".into(),
            label: None,
            description: "Fixture".into(),
            symbol: None,
            icon_url: None,
            version: None,
            source: Some(ExtensionSource {
                url: "https://example.com/fixture.git".into(),
                reference: None,
                subdirectory: None,
            }),
            resolved_revision: "a".repeat(40).into(),
            digest: "b".repeat(64).into(),
            skills: Arc::from(["fixture".into()]),
            hooks: Arc::from([ExtensionHookRecord {
                event: "SessionStart".into(),
                matcher: None,
                command: "true".into(),
                timeout_seconds: 5,
            }]),
            trusted_hook_digest: None,
            mcp_url: None,
            auth: ConnectorAuthSpec::None.into(),
            discovered_tools: Arc::from([]),
            trigger: None,
            webhook_provision: None,
            recipe: None,
            webhook_id: None,
        }
    }

    #[tokio::test]
    async fn uninstall_rejects_an_extension_selected_by_a_bot() {
        let (_root, gateway) = gateway_with_selected_extension().await;
        let rejection = gateway
            .uninstall_extension(EXTENSION_ID.into())
            .await
            .expect_err("selected extension");
        let installed = gateway
            .state
            .lock()
            .await
            .config
            .lock()
            .expect("gateway config")
            .installed_extensions
            .contains_key(EXTENSION_ID);

        assert!(installed);
        assert_eq!(rejection.code, "extension_in_use");
        assert!(rejection.message.contains("Bot @fixture"));
    }

    #[tokio::test]
    async fn hook_trust_persists_and_only_broadcasts_when_changed() {
        let (root, gateway) = gateway_with_selected_extension().await;
        let mut updates = gateway.subscribe();
        for changed in [true, false] {
            let ready = gateway
                .set_extension_hooks_trusted(EXTENSION_ID.into(), "b".repeat(64).into(), true)
                .await
                .unwrap();
            assert!(
                ready
                    .agent_catalog
                    .extensions
                    .iter()
                    .any(|ext| &*ext.id == EXTENSION_ID && ext.hooks_trusted)
            );
            if changed {
                assert!(matches!(
                    updates.try_recv().unwrap().message(),
                    ServerMessage::Ready { .. }
                ));
            } else {
                assert!(matches!(
                    updates.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ));
            }
        }
        let (_, saved) = ConfigStore::open(root.path().join("state")).unwrap();
        let installed = &saved.installed_extensions[EXTENSION_ID];
        assert_eq!(
            installed.trusted_hook_digest.as_ref(),
            Some(&installed.digest)
        );
    }

    #[test]
    fn update_keeps_hook_trust_only_for_the_same_snapshot() {
        let mut installed = installed_extension();
        installed.trusted_hook_digest = Some(Arc::clone(&installed.digest));
        installed.replace_snapshot(installed_extension());
        assert_eq!(
            installed.trusted_hook_digest.as_ref(),
            Some(&installed.digest)
        );

        let changed = InstalledExtension {
            digest: "c".repeat(64).into(),
            ..installed_extension()
        };
        installed.replace_snapshot(changed);
        assert!(installed.trusted_hook_digest.is_none());
    }

    #[tokio::test]
    async fn connector_end_to_end_oauth_dcr_mcp_tools_and_webhook_provision() {
        use http_body_util::{BodyExt as _, Full};
        use hyper::body::{Bytes, Incoming};
        use hyper::server::conn::http1;
        use hyper::service::service_fn;
        use hyper::{Request, Response, StatusCode};
        use hyper_util::rt::TokioIo;
        use serde_json::json;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock server");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let base_for_server = base.clone();
        let deleted_webhook = Arc::new(AtomicBool::new(false));
        let deleted_flag = Arc::clone(&deleted_webhook);

        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let base = base_for_server.clone();
                let deleted = Arc::clone(&deleted_flag);
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let base = base.clone();
                        let deleted = Arc::clone(&deleted);
                        async move {
                            let path = req.uri().path().to_owned();
                            let method = req.method().clone();
                            let auth = req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let resp = match (method.as_str(), path.as_str()) {
                                ("POST", "/mcp") if auth.as_deref() != Some("Bearer tok_live") => {
                                    Response::builder()
                                        .status(StatusCode::UNAUTHORIZED)
                                        .header(
                                            "www-authenticate",
                                            format!(
                                                "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
                                            ),
                                        )
                                        .body(Full::new(Bytes::new()))
                                        .unwrap()
                                }
                                ("GET", "/.well-known/oauth-protected-resource") => Response::builder()
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(
                                        json!({ "authorization_servers": [base] }).to_string(),
                                    )))
                                    .unwrap(),
                                ("GET", "/.well-known/oauth-authorization-server") => {
                                    Response::builder()
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from(
                                            json!({
                                                "authorization_endpoint": format!("{base}/oauth/authorize"),
                                                "token_endpoint": format!("{base}/oauth/token"),
                                                "registration_endpoint": format!("{base}/oauth/register"),
                                            })
                                            .to_string(),
                                        )))
                                        .unwrap()
                                }
                                ("POST", "/oauth/register") => Response::builder()
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(
                                        json!({ "client_id": "dcr_client_1" }).to_string(),
                                    )))
                                    .unwrap(),
                                ("POST", "/oauth/token") => Response::builder()
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(
                                        json!({
                                            "access_token": "tok_live",
                                            "refresh_token": "ref_live",
                                            "expires_in": 3600
                                        })
                                        .to_string(),
                                    )))
                                    .unwrap(),
                                ("POST", "/mcp") => {
                                    let body: serde_json::Value =
                                        serde_json::from_slice(&raw).unwrap_or(json!({}));
                                    let id = body.get("id").cloned().unwrap_or_else(|| json!(1));
                                    let payload = match body.get("method").and_then(|v| v.as_str()) {
                                        Some("initialize") => json!({
                                            "jsonrpc": "2.0", "id": id,
                                            "result": { "protocolVersion": "2025-03-26", "capabilities": {} }
                                        }),
                                        Some("tools/list") => json!({
                                            "jsonrpc": "2.0", "id": id,
                                            "result": {
                                                "tools": [
                                                    {
                                                        "name": "list_items",
                                                        "description": "Read items",
                                                        "inputSchema": { "type": "object", "properties": {} },
                                                        "annotations": { "readOnlyHint": true }
                                                    },
                                                    {
                                                        "name": "send_item",
                                                        "description": "Send item",
                                                        "inputSchema": { "type": "object", "properties": {} }
                                                    }
                                                ]
                                            }
                                        }),
                                        Some("tools/call") => json!({
                                            "jsonrpc": "2.0", "id": id,
                                            "result": { "content": [{ "type": "text", "text": "called-ok" }] }
                                        }),
                                        _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                                    };
                                    Response::builder()
                                        .header("content-type", "application/json")
                                        .header("mcp-session-id", "sess-1")
                                        .body(Full::new(Bytes::from(payload.to_string())))
                                        .unwrap()
                                }
                                ("POST", "/v0/webhooks") if auth.as_deref() == Some("Bearer tok_live") => {
                                    Response::builder()
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from(
                                            json!({ "webhook_id": "wh_99", "secret": "whsec_dGVzdA==" })
                                                .to_string(),
                                        )))
                                        .unwrap()
                                }
                                ("DELETE", "/v0/webhooks/wh_99") => {
                                    deleted.store(true, Ordering::Release);
                                    Response::builder()
                                        .status(StatusCode::NO_CONTENT)
                                        .body(Full::new(Bytes::new()))
                                        .unwrap()
                                }
                                _ => Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(Full::new(Bytes::new()))
                                    .unwrap(),
                            };
                            Ok::<_, std::convert::Infallible>(resp)
                        }
                    });
                    drop(
                        http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await,
                    );
                });
            }
        });

        let (_root, gateway) = gateway_with_selected_extension().await;
        let ready = gateway
            .install_connector(ConnectorSpec {
                name: "demo-mail".into(),
                label: Some("Demo Mail".into()),
                description: "Demo connector".into(),
                symbol: None,
                icon_url: None,
                mcp_url: Some(format!("{base}/mcp").into()),
                auth: ConnectorAuthSpec::Oauth2 {
                    group: None,
                    client_mode: crate::wire::ConnectorOauthClientMode::Dcr,
                    client_id: None,
                    authorization_url: None,
                    token_url: None,
                    scopes: vec![],
                    extra_params: Default::default(),
                    setup_url: None,
                    setup_instructions: None,
                },
                skills: vec![],
                trigger: Some(crate::wire::ReceiverPreset {
                    id: "demo-mail".into(),
                    label: "Demo Mail".into(),
                    symbol: None,
                    instructions: "Automatic".into(),
                    secret_source: crate::wire::ReceiverSecretSource::Provided,
                    suggested_events: vec!["message.received".into()],
                    config: Some(crate::wire::WebhookReceiverConfig {
                        secret_source: crate::wire::ReceiverSecretSource::Provided,
                        auth: ReceiverAuth::Bearer,
                        delivery_id: None,
                        event_type: Some(crate::wire::ReceiverField::Pointer("/event_type".into())),
                        ..Default::default()
                    }),
                }),
                webhook_provision: Some(crate::wire::ConnectorWebhookProvision {
                    create_url: format!("{base}/v0/webhooks").into(),
                    delete_url: Some(format!("{base}/v0/webhooks/{{id}}").into()),
                    body: json!({ "url": "{webhook_url}", "event_types": "{events}" }),
                    id_pointer: "/webhook_id".into(),
                    secret_pointer: "/secret".into(),
                }),
                recipe: None,
            })
            .await
            .expect("install connector");
        let rec = ready
            .agent_catalog
            .extensions
            .iter()
            .find(|e| &*e.id == "connector:demo-mail")
            .expect("installed connector");
        assert_eq!(
            rec.auth_state,
            crate::wire::ConnectorAuthState::Disconnected
        );
        assert!(rec.webhook_path.is_some());

        let outcome = gateway
            .connect_extension(ConnectExtensionRequest {
                id: "connector:demo-mail".into(),
                secret: None,
                client_id: None,
                client_secret: None,
                redirect_uri: Some("http://127.0.0.1:9999/callback".into()),
                webhook_secret: None,
                public_base_url: Some(base.clone()),
            })
            .await
            .expect("start oauth");
        let ConnectExtensionOutcome::OauthStarted {
            state, auth_url, ..
        } = outcome
        else {
            panic!("expected OauthStarted");
        };
        assert!(auth_url.contains("client_id=dcr_client_1"));

        let connected = gateway
            .complete_extension_auth(CompleteExtensionAuthRequest {
                id: "connector:demo-mail".into(),
                state,
                code: Some("code_123".into()),
                access_token: None,
                refresh_token: None,
                expires_in_seconds: None,
                public_base_url: Some(base.clone()),
            })
            .await
            .expect("complete oauth");
        let rec = connected
            .agent_catalog
            .extensions
            .iter()
            .find(|e| &*e.id == "connector:demo-mail")
            .expect("connected record");
        assert_eq!(rec.auth_state, crate::wire::ConnectorAuthState::Connected);
        assert!(rec.webhook_connected);
        assert_eq!(rec.tools.len(), 2);
        assert!(rec.tools[0].read_only);
        assert!(!rec.tools[1].read_only);

        let disconnected = gateway
            .disconnect_extension("connector:demo-mail".into())
            .await
            .expect("disconnect");
        let rec = disconnected
            .agent_catalog
            .extensions
            .iter()
            .find(|e| &*e.id == "connector:demo-mail")
            .expect("disconnected record");
        assert_eq!(
            rec.auth_state,
            crate::wire::ConnectorAuthState::Disconnected
        );
        assert!(rec.tools.is_empty());
        assert!(deleted_webhook.load(Ordering::Acquire));

        server.abort();
    }
}
