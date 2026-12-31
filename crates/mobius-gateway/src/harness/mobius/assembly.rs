use mobius::SessionId;
use mobius::backend::checkpoint::SessionKind;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mobius::Error as MobiusError;
use mobius::agent::{Agent, AgentConfig, create_agent};
use mobius::backend::checkpoint::CheckpointStore;
use mobius::backend::model::provider::{
    BaseUrl, HttpClient, ProviderAuth, ProviderBuildConfig, ProviderCredential, ProviderDefinition,
    provider,
};
use mobius::backend::model::{
    Model, ModelCredentialLifetime, ModelEventSink, ModelOutput, ModelRequest, ModelRouter,
};
use mobius::backend::sandbox::{ApprovalPolicy, Sandbox, SandboxBackend};
use mobius::backend::session_files::SessionFileStore;
use mobius::middleware::artifacts::Artifacts;
use mobius::middleware::attachments::Attachments;
use mobius::middleware::extensions::{Extensions, MANIFEST as EXTENSIONS_MANIFEST};
use mobius::middleware::image_generation::ImageGeneration;
use mobius::middleware::instructions::Instructions;
use mobius::middleware::memory::Memory;
use mobius::middleware::messages::Messages;
use mobius::middleware::sessions::{LiveChats, Sessions};
use mobius::middleware::subagents::Subagents;
use mobius::middleware::tasks::Tasks;
use mobius::middleware::tools::Tools;
use mobius::middleware::{Middleware, MiddlewareStack};
use mobius::protocol::{ModelChoice, ModelInfo, SessionContext, TokenUsage};

use crate::config::{ChatSpec, ConfigStore, CredentialStore, GatewayConfig, local_user_name};
use crate::harness::mobius::extensions::credentials::ConnectorCredentialStore;
use crate::harness::mobius::extensions::{ExtensionStore, ResolvedExtensions};
use crate::harness::mobius::middleware_manifest::{
    BuiltinMiddleware, MIDDLEWARE, MiddlewareRegistration, MobiusSettings,
};
use crate::harness::mobius::persistent_chat::{PersistentChat, PrivateCheck};
use crate::harness::mobius::provider_catalog::{
    CatalogRoute, CredentialedInstances, catalog_routes, configured_model_providers,
    configured_model_routes, credential_is_configured, default_instance,
};
use crate::sandbox::GatewaySandbox;
use crate::wire::{
    AgentComposition, MiddlewareConfig, ProviderConfig, ProviderEndpointAuth,
    RoutineInteractionPolicy,
};
use crate::{Error, Result};

pub(crate) async fn run_discovery<T, F>(
    discovery_gate: Arc<tokio::sync::Mutex<()>>,
    operation: F,
) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let guard = discovery_gate.lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        operation()
    })
    .await
    .map_err(|error| Error::Internal(format!("agent discovery task failed: {error}")))?
}

/// Each Bot's cached preparation. A refresh advances the generation, so a preparation
/// that started before it is never cached.
#[derive(Default)]
pub(crate) struct PreparedBots {
    cache: tokio::sync::Mutex<BTreeMap<Arc<str>, Arc<PreparedBot>>>,
    generation: std::sync::atomic::AtomicU64,
}

impl PreparedBots {
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The cached preparation of `bot` from provider `epoch`, while it is still current.
    pub(crate) async fn current(
        &self,
        bot: &crate::wire::BotRecord,
        epoch: u64,
    ) -> Option<Arc<PreparedBot>> {
        self.cache
            .lock()
            .await
            .get(&*bot.id)
            .filter(|prepared| prepared.matches_runtime(bot) && prepared.epoch == epoch)
            .map(Arc::clone)
    }

    /// Caches `prepared` unless a refresh since `generation` or `still_current` made it
    /// stale, keeping a current preparation another chat cached first. `None` means stale.
    pub(crate) async fn store(
        &self,
        generation: u64,
        epoch: u64,
        bot: &crate::wire::BotRecord,
        prepared: Result<PreparedBot>,
        still_current: impl FnOnce() -> Result<bool>,
    ) -> Result<Option<Arc<PreparedBot>>> {
        let mut cache = self.cache.lock().await;
        if generation != self.generation() || !still_current()? {
            return Ok(None);
        }
        if let Some(cached) = cache
            .get(&*bot.id)
            .filter(|cached| cached.matches_runtime(bot) && cached.epoch == epoch)
        {
            return Ok(Some(Arc::clone(cached)));
        }
        let prepared = Arc::new(prepared?);
        if let Some(previous) = cache.insert(Arc::clone(&bot.id), Arc::clone(&prepared)) {
            previous.invalidate();
        }
        drop(cache);
        Ok(Some(prepared))
    }

    /// Makes every preparation `stale` selects, and every one still in flight, unusable.
    pub(crate) async fn invalidate<E>(
        &self,
        mut stale: impl FnMut(&PreparedBot) -> std::result::Result<bool, E>,
    ) -> std::result::Result<(), E> {
        let cache = self.cache.lock().await;
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        for prepared in cache.values() {
            if stale(prepared)? {
                prepared.invalidate();
            }
        }
        drop(cache);
        Ok(())
    }

    pub(crate) async fn remove(&self, bot_id: &str) {
        self.cache.lock().await.remove(bot_id);
    }

    /// Caches `prepared` for its Bot, retiring the preparation it replaces.
    pub(crate) async fn replace(&self, prepared: PreparedBot) {
        let previous = self
            .cache
            .lock()
            .await
            .insert(Arc::clone(&prepared.bot.id), Arc::new(prepared));
        if let Some(previous) = previous {
            previous.invalidate();
        }
    }
}

pub(crate) struct PreparedBot {
    pub(crate) bot: Arc<crate::wire::BotRecord>,
    /// The möbius composition `bot` was prepared from.
    composition: Arc<AgentComposition>,
    pub(crate) epoch: u64,
    stale: std::sync::atomic::AtomicBool,
    pub(crate) providers: Vec<ProviderConfig>,
    models: Arc<ModelRouter>,
    context_window: i64,
    model_providers: BTreeMap<Arc<str>, String>,
    /// The Bot's middleware settings, parsed when it was validated.
    pub(crate) settings: Arc<MobiusSettings>,
    /// The configured voice route when voice is on; `Some(None)` uses the default voice.
    pub(crate) voice: Option<Option<Arc<str>>>,
    extensions: ResolvedExtensions,
    connector_credentials: Arc<ConnectorCredentialStore>,
    computer_runtime: Option<crate::computer_runtime::PreparedComputer>,
    computer_config: Arc<crate::computer_runtime::ComputerConfig>,
    subagent_limits: Option<mobius::middleware::subagents::SubagentLimits>,
}

impl PreparedBot {
    #[cfg(test)]
    pub(crate) fn test_models(&mut self, models: Arc<ModelRouter>) {
        self.models = models;
    }

    pub(crate) fn matches_runtime(&self, bot: &crate::wire::BotRecord) -> bool {
        !self.stale.load(std::sync::atomic::Ordering::Acquire)
            && crate::harness::same_runtime(&self.bot, &bot.description, &bot.config.config)
    }

    pub(crate) fn uses_extension(&self, id: &str) -> bool {
        self.composition.extensions.contains(id)
    }

    pub(crate) fn invalidate(&self) {
        self.stale.store(true, std::sync::atomic::Ordering::Release);
    }

    /// The agent's and voice's system prompt: the Bot's description as its preamble.
    pub(crate) fn instructions(&self) -> String {
        crate::harness::compose_instructions(&self.bot.description, &self.composition.system_prompt)
    }

    pub(crate) fn with_computer_runtime(
        mut self,
        computer_runtime: Option<crate::computer_runtime::PreparedComputer>,
    ) -> Self {
        self.computer_runtime = computer_runtime;
        self
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bot preparation passes each owned runtime handle explicitly"
)]
pub(crate) fn prepare_bot<'a>(
    gateway: &GatewayConfig,
    bot: crate::bots::RuntimeBot,
    store: &'a ConfigStore,
    credentials: &CredentialStore,
    connector_credentials: Arc<ConnectorCredentialStore>,
    session_files: Arc<SessionFileStore>,
    epoch: u64,
    computer_config: Arc<crate::computer_runtime::ComputerConfig>,
) -> impl std::future::Future<Output = Result<PreparedBot>> + Send + use<'a> {
    // Resolve configuration while its owner can lend a lock guard; only runtime preparation awaits.
    let prepared = build_prepared_bot(
        gateway,
        bot,
        store,
        credentials,
        connector_credentials,
        session_files,
        epoch,
        computer_config,
    );
    async move {
        let prepared = prepared?;
        let computer_runtime = crate::computer_runtime::prepare(
            store.state_dir(),
            &prepared.composition.middleware,
            &prepared.computer_config,
        )
        .await?;
        Ok(prepared.with_computer_runtime(computer_runtime))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bot preparation passes each owned runtime handle explicitly"
)]
pub(crate) fn build_prepared_bot(
    gateway: &GatewayConfig,
    crate::bots::RuntimeBot {
        record: bot,
        composition,
        settings,
    }: crate::bots::RuntimeBot,
    store: &ConfigStore,
    credentials: &CredentialStore,
    connector_credentials: Arc<ConnectorCredentialStore>,
    session_files: Arc<SessionFileStore>,
    epoch: u64,
    computer_config: Arc<crate::computer_runtime::ComputerConfig>,
) -> Result<PreparedBot> {
    let config = &*composition;
    let credentialed =
        CredentialedInstances::resolve(&gateway.configured_providers, store, credentials)?;
    let model_providers = configured_model_providers(gateway, &credentialed)?;
    let available = match gateway.configured_providers.get(&config.provider.instance) {
        Some(configured) => credentialed.contains(&configured.selection),
        None => credential_is_configured(&config.provider, store, credentials)?,
    };
    let (models, context_window) = if available {
        build_models(
            gateway,
            &config.provider,
            &credentialed,
            store,
            credentials,
            session_files,
        )?
    } else {
        unavailable_models(
            gateway,
            &config.provider,
            &credentialed,
            store,
            credentials,
            session_files,
        )?
    };
    let voice = config
        .middleware
        .enabled(mobius::middleware::voice::MANIFEST.id)
        .then(|| settings.voice_model.as_ref().map(Arc::clone));
    let extensions =
        ExtensionStore::new(store).resolve(gateway, &config.extensions, &connector_credentials)?;
    let providers = std::iter::once(config.provider.clone()) // rules-allow: the prepared catalog owns its provider selections
        .chain(
            gateway
                .configured_providers
                .values()
                .filter(|provider| provider.selection.instance != config.provider.instance)
                .map(|provider| provider.selection.clone()), // rules-allow: the prepared catalog owns its provider selections
        )
        .collect();
    let subagent_limits = (mobius::middleware::subagents::MANIFEST.required
        || config
            .middleware
            .enabled(mobius::middleware::subagents::MANIFEST.id))
    .then(|| crate::harness::mobius::middleware_manifest::subagent_limits(&config.middleware))
    .transpose()?;
    Ok(PreparedBot {
        stale: std::sync::atomic::AtomicBool::new(false),
        providers,
        bot,
        composition,
        epoch,
        models,
        context_window,
        model_providers,
        settings,
        voice,
        extensions,
        connector_credentials,
        computer_runtime: None,
        computer_config,
        subagent_limits,
    })
}

pub(crate) struct BuiltAgent {
    pub(crate) agent: Agent,
    pub(crate) model_router: Arc<ModelRouter>,
    pub(crate) sandbox: Arc<Sandbox>,
    pub(crate) gateway_sandbox: Arc<GatewaySandbox>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "the headless composition root keeps its runtime dependencies explicit"
)]
pub(crate) async fn assemble(
    gateway: Arc<Mutex<GatewayConfig>>,
    usage_store: Arc<crate::config::UsageStore>,
    chat: &ChatSpec,
    store: &ConfigStore,
    checkpoints: Arc<dyn CheckpointStore>,
    memory: Arc<Memory>,
    session_files: Arc<SessionFileStore>,
    discovery_gate: Arc<tokio::sync::Mutex<()>>,
    desktop: Arc<crate::computer_runtime::desktop::DesktopControl>,
    remote_desktop: Arc<crate::computer_runtime::remote_desktop::RemoteDesktop>,
    session_id: SessionId,
    origin_label: &str,
    prepared: Arc<PreparedBot>,
    live_chats: Arc<dyn LiveChats>,
    host_access: crate::host::HostAccess,
) -> Result<BuiltAgent> {
    let (workspace_path, execution, telemetry, tls, private_desktop_dirs) = {
        let config = crate::config::lock(&gateway)?;
        // The snapshot outlives the configuration lock.
        (
            chat.execution_root(store.state_dir(), config.tls.as_ref())?,
            config.execution.clone(), // rules-allow: snapshot taken under the configuration lock
            config.telemetry.clone(), // rules-allow: snapshot taken under the configuration lock
            config.tls.clone(),       // rules-allow: snapshot taken under the configuration lock
            [
                config.computer.browser.profile_directory.clone(), // rules-allow: sandbox setup owns the paths after unlocking the config
                config.computer.desktop.socket_directory.clone(), // rules-allow: sandbox setup owns the paths after unlocking the config
            ],
        )
    };
    let models = Arc::clone(&prepared.models);
    let context_window = prepared.context_window;
    let approval_policy = prepared.settings.approval_policy;
    let project = chat.workspace.is_some();
    let memory_override = chat.memory;
    let attached_folders = chat.attached_folders.clone(); // rules-allow: the discovery task owns the chat's folder list
    let state_dir = store.state_dir().to_path_buf();
    let token_estimate = execution.token_estimate;
    let resources = Arc::clone(&prepared);
    let gateway_for_middleware = Arc::clone(&gateway);
    // Hidden routine and channel chats may carry third-party input.
    let live_chats = chat.catalog_visible.then_some(live_chats);
    let (gateway_sandbox, sandbox, mut entries) = run_discovery(discovery_gate, move || {
        let settings = &resources.composition.middleware;
        let computer_runtime = &resources.computer_runtime;
        let tls_keys = tls.as_ref().map(|tls| tls.private_key.as_path());
        if let Some(hook) = &telemetry.activity_hook {
            hook.validate_roots(
                [&state_dir, &workspace_path]
                    .into_iter()
                    .chain(attached_folders.iter())
                    .map(std::path::PathBuf::as_path),
            )?;
        }
        let resolved_extensions = &resources.extensions;
        let extensions = (EXTENSIONS_MANIFEST.required || settings.enabled(EXTENSIONS_MANIFEST.id))
            .then(|| {
                let (connector_count, remote_tools) = resolved_extensions.remote_tools(
                    &resources.connector_credentials,
                    resources.settings.connector_writes,
                );
                Extensions::installed(
                    &workspace_path,
                    resolved_extensions.skill_roots.iter().cloned(), // rules-allow: the prepared Bot keeps its roots for later chats
                    resolved_extensions
                        .plugins
                        .iter()
                        .map(|plugin| plugin.activation(&gateway_for_middleware)),
                )
                .map(|ext| ext.with_tools(connector_count, remote_tools))
            })
            .transpose()?;
        let mut read_roots = extensions
            .as_ref()
            .map_or_else(Vec::new, Extensions::resource_roots);
        if let Some(computer) = computer_runtime {
            read_roots.extend(crate::computer_runtime::resource_roots(
                &computer.directory,
                &resources.computer_config,
                &state_dir,
                &workspace_path,
                &attached_folders,
            )?);
        }
        let output_bytes =
            mobius::backend::sandbox::OutputLimit::new(resources.settings.tool_output_bytes.get())?;
        let credential_environment = telemetry
            .sinks
            .iter()
            .filter_map(|sink| sink.bearer_env.as_deref())
            .collect::<Vec<_>>();
        let bearer_files = telemetry
            .sinks
            .iter()
            .filter_map(|sink| sink.bearer_file.as_ref())
            .map(|file| state_dir.join(file))
            .filter(|path| path.exists());
        let gateway_sandbox = Arc::new(
            GatewaySandbox::new_configured(
                &workspace_path,
                &state_dir,
                tls_keys,
                &execution,
                output_bytes,
                &credential_environment,
            )?
            .with_desktop(desktop)
            .with_remote_desktop(remote_desktop)
            .with_file_roots(
                private_desktop_dirs
                    .into_iter()
                    .flatten()
                    .chain(bearer_files),
                &attached_folders,
                &read_roots,
            )?,
        );
        let backend: Arc<dyn SandboxBackend> = Arc::<GatewaySandbox>::clone(&gateway_sandbox); // rules-allow: the sandbox and the returned agent share the backend
        let sandbox = Sandbox::new(Arc::clone(&backend), approval_policy)
            .approval_expiry(Duration::from_secs(execution.approval_expiry_seconds))?
            .tool_output_limit(output_bytes)
            .background_command_limit(resources.settings.background_commands);
        let middleware = build_middleware(
            &resources,
            &workspace_path,
            ChatMemory {
                store: &memory,
                chat_override: memory_override,
            },
            &session_files,
            extensions.map(|extensions| (extensions, backend)),
            live_chats,
            project,
        )?;
        let sandbox = if attached_folders.is_empty() {
            sandbox
        } else {
            sandbox.attached_folders(workspace_path, attached_folders)
        };
        Ok((gateway_sandbox, Arc::new(sandbox), middleware))
    })
    .await?;
    let mut metadata = checkpoints
        .load(&session_id)
        .await?
        .map_or_default(|checkpoint| checkpoint.metadata);
    metadata.extend(chat.metadata()?);
    let workspace = chat.workspace_info();
    let workspace_label = workspace
        .as_ref()
        .map(|workspace| workspace.path.display().to_string());
    let usage_resources = Arc::clone(&prepared);
    let max_model_steps =
        usize::try_from(prepared.composition.max_model_steps).map_err(|error| {
            Error::Invalid(format!(
                "maximum model steps exceed this platform's supported range: {error}"
            ))
        })?;
    match chat.kind {
        SessionKind::Persistent => {
            if project || !chat.catalog_visible {
                return Err(Error::Invalid(
                    "Persistent Chat must be visible and project-free".into(),
                ));
            }
            entries.push(Arc::new(PersistentChat::new(
                Arc::clone(&prepared.bot.id),
                host_access,
            )));
        }
        SessionKind::Check => entries.push(Arc::new(PrivateCheck)),
        SessionKind::Chat | SessionKind::Run => {}
    }
    let system_prompt = prepared.instructions();
    let agent_config = AgentConfig::new(
        models,
        Arc::clone(&sandbox),
        checkpoints,
        MiddlewareStack::new(entries)?,
        system_prompt,
    )
    .context_window(context_window)
    .token_estimate(token_estimate)
    .catalog_visible(chat.catalog_visible)
    .kind(chat.kind)
    .initial_replay_batches(0)
    .override_saved_model_route()
    .max_model_steps(max_model_steps)
    .metadata(metadata)
    .usage_observer(move |route, usage| {
        let resources = Arc::clone(&usage_resources);
        let store = Arc::clone(&usage_store);
        Box::pin(async move {
            let provider = resources.model_providers.get(route).ok_or_else(|| {
                MobiusError::Invalid(
                    "model route is not in the configured gateway usage catalog".into(),
                )
            })?;
            publish_usage(store, provider, usage).await
        })
    })
    .session_context(SessionContext {
        owner_id: Arc::clone(&chat.bot_id),
        user_name: local_user_name(),
        workspace_id: workspace.map(|workspace| workspace.id),
        workspace_label,
        origin_label: Some(origin_label.into()),
        ..SessionContext::default()
    });
    let agent_config = agent_config.session_id(session_id);
    let agent = create_agent(agent_config).await?;
    let model_router = agent.model_router();
    Ok(BuiltAgent {
        agent,
        model_router,
        sandbox,
        gateway_sandbox,
    })
}

// Usage publication is serialized before entering the blocking pool, including across chats.
static USAGE_PUBLICATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn publish_usage(
    store: Arc<crate::config::UsageStore>,
    provider: &str,
    usage: &TokenUsage,
) -> mobius::Result<()> {
    let guard = USAGE_PUBLICATION.lock().await;
    let provider = provider.to_owned();
    let usage = *usage;
    tokio::task::spawn_blocking(move || {
        // Keep admission occupied until atomic publication finishes, even after caller cancellation.
        let _guard = guard;
        store
            .record(&provider, &usage)
            .map_err(|error| MobiusError::Internal(error.to_string()))
    })
    .await
    .map_err(|error| MobiusError::Internal(format!("usage publication task failed: {error}")))?
}

// ponytail: one gateway per process, so every Bot shares one provider outage table.
static PROVIDER_HEALTH: std::sync::LazyLock<Arc<mobius::backend::model::ProviderHealth>> =
    std::sync::LazyLock::new(Arc::default);

fn build_models(
    gateway: &GatewayConfig,
    selection: &ProviderConfig,
    credentialed: &CredentialedInstances<'_>,
    store: &ConfigStore,
    credentials: &CredentialStore,
    session_files: Arc<SessionFileStore>,
) -> Result<(Arc<ModelRouter>, i64)> {
    let definition = provider(&selection.provider)?;
    let configured = gateway
        .configured_providers
        .get(&selection.instance)
        .ok_or_else(|| Error::Invalid("active provider is not in the configured catalog".into()))?;
    let selected = crate::harness::mobius::provider_catalog::selected_route(
        definition,
        Some(configured),
        selection,
    );
    let mut catalog = catalog_routes(definition, configured, selection);
    catalog.extend(
        configured_model_routes(
            &gateway.configured_providers,
            default_instance(gateway),
            credentialed,
        )?
        .into_iter()
        .filter(|route| route.provider.instance != selection.instance),
    );
    // Validation keeps the selected route in the catalog; it leads the router.
    catalog.sort_by_key(|route| *route.choice.route != *selected.route);
    let media = crate::harness::mobius::provider_catalog::media_routes(
        &gateway.configured_providers,
        Some(credentialed),
    )?;
    catalog.extend(media.images.into_iter().chain(media.voices));
    let routes = instantiate_routes(catalog, store, credentials, &gateway.model_transport)?;
    let mut routes = routes.into_iter();
    let first = routes
        .next()
        .ok_or_else(|| Error::Invalid("provider has no model routes".into()))?;
    let mut router = ModelRouter::new(Arc::clone(&first.choice.route), first.model)
        .session_files(session_files)
        .provider_health(Arc::clone(&PROVIDER_HEALTH));
    router.set_credential_lifetime(&first.choice.route, first.lifetime)?;
    router.set_context_group(&first.choice.route, first.instance)?;
    router.configure_choice(first.choice)?;
    for route in routes {
        if route.capability == Some(mobius::protocol::ModelCapability::ImageGeneration)
            && let Some(p) = gateway.configured_providers.get(&route.instance)
            && (route.choice.reasoning_effort.is_none()
                || p.image_defaults.contains_key(route.choice.model.as_ref()))
        {
            let defaults = super::provider_catalog::image_defaults(
                provider(&p.selection.provider)?,
                p,
                &route.choice.model,
            );
            if defaults != Default::default() {
                router.set_image_defaults(Arc::clone(&route.choice.route), defaults);
            }
        }
        register_route(&mut router, route)?;
    }
    Ok((Arc::new(router), selected.context_window))
}

fn register_route(router: &mut ModelRouter, route: RouteValue) -> Result<()> {
    match route.capability {
        Some(mobius::protocol::ModelCapability::RealtimeVoice) => {
            router.register_voice(route.model, route.choice, route.lifetime)?;
        }
        Some(mobius::protocol::ModelCapability::ImageGeneration) => {
            router.register_image(route.model, route.choice, route.lifetime)?;
        }
        _ => {
            router.register(Arc::clone(&route.choice.route), route.model)?;
            router.set_credential_lifetime(&route.choice.route, route.lifetime)?;
            router.set_context_group(&route.choice.route, route.instance)?;
            router.configure_choice(route.choice)?;
        }
    }
    Ok(())
}

pub(crate) fn instantiate_routes(
    catalog: Vec<CatalogRoute>,
    store: &ConfigStore,
    credentials: &CredentialStore,
    transport: &mobius::backend::model::ModelTransportSettings,
) -> Result<Vec<RouteValue>> {
    let http = transport.streaming_client()?;
    let mut provider_credentials =
        BTreeMap::<String, (ProviderCredential, ModelCredentialLifetime)>::new();
    let mut routes: Vec<RouteValue> = Vec::with_capacity(catalog.len());
    for route in catalog {
        // Media requests carry their selected model/variant; share the adapter,
        // keeping a separate revocation cursor for each route.
        if route.capability.is_some()
            && let Some(previous) = routes.iter().find(|previous| {
                previous.instance == route.provider.instance
                    && previous.capability == route.capability
            })
        {
            routes.push(RouteValue {
                instance: route.provider.instance,
                capability: route.capability,
                choice: route.choice,
                model: Arc::clone(&previous.model),
                lifetime: previous.lifetime.clone(), // rules-allow: each route keeps its own revocation cursor
            });
            continue;
        }
        let definition = provider(&route.provider.provider)?;
        let base_url = definition.resolve_base_url(route.provider.base_url.as_ref());
        let (credential, lifetime) =
            if let Some(credential) = provider_credentials.get(route.provider.instance.as_str()) {
                credential.clone() // rules-allow: routes of one instance share its credential
            } else {
                let credential = resolve_credential(
                    &route.provider,
                    definition,
                    &base_url,
                    store,
                    credentials,
                    transport,
                )?;
                provider_credentials.insert(route.provider.instance.clone(), credential.clone()); // rules-allow: the cache keeps the credential for later routes
                credential
            };
        routes.push(build_route(
            route, definition, credential, lifetime, base_url, &http, transport,
        )?);
    }
    Ok(routes)
}

pub(crate) fn resolve_credential(
    selection: &ProviderConfig,
    definition: &ProviderDefinition,
    base_url: &BaseUrl,
    store: &ConfigStore,
    credentials: &CredentialStore,
    transport: &mobius::backend::model::ModelTransportSettings,
) -> Result<(ProviderCredential, ModelCredentialLifetime)> {
    if selection.endpoint_auth == ProviderEndpointAuth::Credentialless {
        return Ok((
            ProviderCredential::Credentialless,
            ModelCredentialLifetime::default(),
        ));
    }
    match definition.auth() {
        ProviderAuth::ApiKey(default_env) => {
            if let Some(value) =
                credentials.get(&selection.instance, definition.id(), Some(base_url))?
            {
                return Ok((ProviderCredential::ApiKey(value.api_key), value.lifetime));
            }
            if !definition.uses_default_endpoint(Some(base_url.as_str())) {
                return Err(Error::Invalid(format!(
                    "set a credential for `{}`",
                    definition.id()
                )));
            }
            let value = std::env::var(default_env).map_err(|error| {
                Error::Invalid(format!(
                    "set a credential for `{}` ({default_env}: {error})",
                    definition.id()
                ))
            })?;
            if value.trim().is_empty() {
                return Err(Error::Invalid(format!(
                    "credential environment variable {default_env} is empty"
                )));
            }
            Ok((ProviderCredential::ApiKey(value), Default::default()))
        }
        ProviderAuth::Browser(auth) => auth
            .load_with_transport(&store.provider_auth_path(), *transport)
            .map(|credential| (credential, Default::default()))
            .map_err(Error::from),
    }
}

pub(crate) fn build_route(
    route: CatalogRoute,
    definition: &'static ProviderDefinition,
    credential: ProviderCredential,
    lifetime: ModelCredentialLifetime,
    base_url: BaseUrl,
    http: &HttpClient,
    transport: &mobius::backend::model::ModelTransportSettings,
) -> Result<RouteValue> {
    let base_url = Some(route.operation_base(definition, base_url)?);
    let config = ProviderBuildConfig {
        capability: route.capability,
        credential,
        model: route.provider.model,
        base_url,
        reasoning_effort: route.provider.reasoning_effort,
        service_tier: route.provider.service_tier,
        web_search: route.provider.web_search,
        tool_discovery: Some(route.choice.tool_discovery),
        http: http.clone(), // rules-allow: each provider adapter owns a handle to the shared HTTP client
        transport: *transport,
    };
    let model = definition.build(config)?;
    let mut choice = route.choice;
    if route.capability.is_none() {
        choice.supports_image_input = model.supports_image_input();
        choice.supports_image_generation = model.supports_image_generation();
    }
    Ok(RouteValue {
        instance: route.provider.instance,
        capability: route.capability,
        choice,
        model,
        lifetime,
    })
}

pub(crate) struct RouteValue {
    pub(crate) instance: String,
    capability: Option<mobius::protocol::ModelCapability>,
    pub(crate) lifetime: ModelCredentialLifetime,
    pub(crate) choice: ModelChoice,
    pub(crate) model: Arc<dyn Model>,
}

struct UnavailableModel {
    info: ModelInfo,
    supports_image_input: bool,
}

impl Model for UnavailableModel {
    fn info(&self) -> ModelInfo {
        ModelInfo {
            model: Arc::clone(&self.info.model),
            reasoning_effort: self.info.reasoning_effort.as_ref().map(Arc::clone),
        }
    }

    fn supports_image_input(&self) -> bool {
        self.supports_image_input
    }

    fn respond<'a>(
        &'a self,
        _request: ModelRequest<'a>,
        _events: ModelEventSink,
    ) -> mobius::BoxFuture<'a, mobius::Result<ModelOutput>> {
        Box::pin(async {
            Err(MobiusError::Auth(
                "the selected provider is not configured on this gateway".into(),
            ))
        })
    }
}

fn unavailable_models(
    gateway: &GatewayConfig,
    selection: &ProviderConfig,
    credentialed: &CredentialedInstances<'_>,
    store: &ConfigStore,
    credentials: &CredentialStore,
    session_files: Arc<SessionFileStore>,
) -> Result<(Arc<ModelRouter>, i64)> {
    let definition = provider(&selection.provider)?;
    let configured = gateway.configured_providers.get(&selection.instance);
    let crate::harness::mobius::provider_catalog::SelectedRoute {
        route,
        effort,
        preset,
        context_window,
    } = crate::harness::mobius::provider_catalog::selected_route(definition, configured, selection);
    let effort: Option<Arc<str>> = effort.map(Arc::from);
    let route: Arc<str> = route.into();
    let model_id: Arc<str> = selection.model.as_str().into();
    let model: Arc<dyn Model> = Arc::new(UnavailableModel {
        info: ModelInfo {
            model: Arc::clone(&model_id),
            reasoning_effort: effort.as_ref().map(Arc::clone),
        },
        supports_image_input: definition.supports_image_input(),
    });
    let mut router = ModelRouter::new(Arc::clone(&route), model).session_files(session_files);
    router.configure_choice(ModelChoice {
        route,
        group: Arc::clone(&model_id),
        model: model_id,
        reasoning_effort: effort,
        variant_label: None,
        context_window: Some(context_window),
        supports_image_input: definition.supports_image_input(),
        supports_image_generation: false,
        supports_realtime_voice: false,
        tool_discovery: configured.zip(preset).map_or_else(
            || definition.tool_discovery(&selection.model, selection.base_url.as_deref()),
            |(configured, model)| {
                crate::harness::mobius::provider_catalog::catalog_tool_discovery(
                    definition,
                    configured,
                    &configured.selection,
                    model,
                )
            },
        ),
    })?;
    let media = crate::harness::mobius::provider_catalog::media_routes(
        &gateway.configured_providers,
        Some(credentialed),
    )?;
    let catalog = media.images.into_iter().chain(media.voices).collect();
    for route in instantiate_routes(catalog, store, credentials, &gateway.model_transport)? {
        register_route(&mut router, route)?;
    }
    Ok((Arc::new(router), context_window))
}

/// The memory store and the chat's override of its Bot's memory setting.
#[derive(Clone, Copy)]
struct ChatMemory<'a> {
    store: &'a Memory,
    chat_override: Option<bool>,
}

/// Whether a chat installs `feature`: as its Bot sets it, except a chat's memory override.
fn installs(
    feature: &MiddlewareRegistration,
    settings: &MiddlewareConfig,
    chat_override: Option<bool>,
) -> bool {
    match (feature.kind, chat_override) {
        (BuiltinMiddleware::Memory, Some(memory)) => memory,
        _ => feature.manifest.required || settings.enabled(feature.manifest.id),
    }
}

fn build_middleware(
    prepared: &PreparedBot,
    workspace: &std::path::Path,
    memory: ChatMemory<'_>,
    session_files: &Arc<SessionFileStore>,
    mut extensions: Option<(Extensions, Arc<dyn SandboxBackend>)>,
    mut live_chats: Option<Arc<dyn LiveChats>>,
    project: bool,
) -> Result<Vec<Arc<dyn Middleware>>> {
    let settings = &prepared.composition.middleware;
    let memory_installed = MIDDLEWARE.iter().any(|feature| {
        matches!(feature.kind, BuiltinMiddleware::Memory)
            && installs(feature, settings, memory.chat_override)
    });
    let mut entries: Vec<Arc<dyn Middleware>> = Vec::new();
    for feature in MIDDLEWARE
        .iter()
        .filter(|feature| installs(feature, settings, memory.chat_override))
    {
        let middleware: Arc<dyn Middleware> =
            match feature.kind {
                BuiltinMiddleware::Sandbox | BuiltinMiddleware::PersistentChat => continue,
                BuiltinMiddleware::Attachments => {
                    let attachments = Attachments::new(Arc::clone(session_files));
                    Arc::new(if project {
                        attachments.with_workspace(workspace)?
                    } else {
                        attachments
                    })
                }
                BuiltinMiddleware::Artifacts => Arc::new(Artifacts::new(Arc::clone(session_files))),
                BuiltinMiddleware::IntelligentUi => {
                    Arc::new(mobius::middleware::intelligent_ui::IntelligentUi)
                }
                BuiltinMiddleware::ImageGeneration => Arc::new(ImageGeneration::from_settings(
                    Arc::clone(&prepared.models),
                    Arc::clone(session_files),
                    |id| settings.setting(mobius::middleware::image_generation::MANIFEST.id, id),
                )),
                BuiltinMiddleware::Tools => {
                    let tools = if project {
                        Tools::coding(Arc::clone(session_files))
                    } else {
                        Tools::reading(Arc::clone(session_files))
                    };
                    Arc::new(tools.tool_mode(prepared.settings.tool_mode).repeat_limits(
                        prepared.settings.repeat_warning_calls,
                        prepared.settings.repeat_stop_calls,
                    ))
                }
                BuiltinMiddleware::Instructions => {
                    // Optional workspace guidance can be present but unavailable offline.
                    let Ok(guidance) = Instructions::discover(project.then_some(workspace)) else {
                        continue;
                    };
                    Arc::new(guidance)
                }
                BuiltinMiddleware::Memory => Arc::new(
                    memory
                        .store
                        .for_chat(|id| settings.setting(feature.manifest.id, id))?,
                ),
                BuiltinMiddleware::Extensions => {
                    let (extensions, backend) = extensions
                        .take()
                        .ok_or_else(|| Error::Internal("extensions were not discovered".into()))?;
                    Arc::new(extensions.start_hooks(backend)?)
                }
                BuiltinMiddleware::Questions => {
                    Arc::new(mobius::middleware::questions::Questions::default())
                }
                BuiltinMiddleware::Tasks => Arc::new(Tasks),
                BuiltinMiddleware::Clock => {
                    Arc::new(mobius::middleware::clock::Clock::from_settings(|id| {
                        settings.setting(feature.manifest.id, id)
                    })?)
                }
                BuiltinMiddleware::Subagents => {
                    let middleware = Subagents::new(prepared.subagent_limits.ok_or_else(|| {
                        Error::Internal("subagent limits were not prepared".into())
                    })?)
                    .session_files(Arc::clone(session_files));
                    let middleware = match prepared.settings.subagent_model_route.as_deref() {
                        Some(route) => middleware.default_model(route),
                        None => middleware,
                    };
                    Arc::new(middleware)
                }
                BuiltinMiddleware::Messages => Arc::new(Messages::new(
                    prepared.settings.max_pending_messages,
                    prepared.settings.message_delivery,
                )),
                BuiltinMiddleware::Voice => Arc::new(mobius::middleware::voice::Voice),
                BuiltinMiddleware::ComputerControl => {
                    let prepared = prepared.computer_runtime.as_ref().ok_or_else(|| {
                        Error::Internal("computer runtime was not prepared".into())
                    })?;
                    Arc::new(mobius::middleware::computer_control::ComputerControl::new(
                        Arc::clone(session_files),
                        Arc::clone(&prepared.runtime),
                    ))
                }
                BuiltinMiddleware::Compaction => {
                    Arc::new(mobius::middleware::compaction::Compaction::from_settings(
                        |id| settings.setting(feature.manifest.id, id),
                    )?)
                }
                BuiltinMiddleware::Sessions => {
                    let sessions = Sessions::new(
                        prepared.settings.session_page_size,
                        Some(Arc::clone(session_files)),
                        live_chats.take(),
                    );
                    Arc::new(if memory_installed {
                        sessions.memory_pages(memory.store.pages())
                    } else {
                        sessions
                    })
                }
            };
        entries.push(middleware);
    }
    Ok(entries)
}

/// What chats composed from `config` can do, choosing the voice by the router's rule.
pub(crate) fn bot_capabilities(
    middleware: &MiddlewareConfig,
    voice_model: Option<&str>,
    voices: &crate::harness::mobius::provider_catalog::VoiceRoutes,
) -> crate::wire::BotCapabilities {
    let voice = if middleware.enabled(mobius::middleware::voice::MANIFEST.id) {
        match voices.select(voice_model) {
            Ok((route, waits_for_session_started)) => crate::wire::VoiceCapability::Ready {
                route: Arc::clone(route),
                waits_for_session_started,
            },
            Err(reason) => crate::wire::VoiceCapability::Unavailable {
                reason: reason.into(),
            },
        }
    } else {
        crate::wire::VoiceCapability::Off
    };
    crate::wire::BotCapabilities {
        attachments: middleware.enabled(mobius::middleware::attachments::MANIFEST.id),
        computer: middleware.enabled(mobius::middleware::computer_control::MANIFEST.id),
        voice,
        memory: {
            let enabled = middleware.enabled(mobius::middleware::memory::MANIFEST.id);
            crate::wire::BotMemory {
                enabled,
                global: enabled,
            }
        },
    }
}

/// Whether unattended routine work with `policy` can stop for a human decision.
pub(crate) const fn routine_interaction_policy(policy: ApprovalPolicy) -> RoutineInteractionPolicy {
    match policy {
        ApprovalPolicy::Ask => RoutineInteractionPolicy::MayPauseForApproval,
        ApprovalPolicy::Allow | ApprovalPolicy::AllowNetwork | ApprovalPolicy::FullAccess => {
            RoutineInteractionPolicy::Unattended
        }
    }
}

#[cfg(test)]
mod tests;
