//! Model, Gateway, multi-provider direct broker, key-scoped rate-pacer
//! sharing, and Brave Search broker resolution.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::env;
use std::fmt;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use harness_client::{
    DEFAULT_BRAVE_BASE_URL, DirectBroker, DirectClient, RateLimit, WebSearchResource,
};
use runvil::effect::Round;
use runvil::harness::{InferenceBroker, OfflineBroker, PieceSink};
use runvil::model::{
    Completion, CompletionOptions, Message, ModelBinding, ModelCatalog, ModelId, ModelInfo,
    ModelRole,
};
use runvil::{BoxFuture, Error, ErrorCode, ErrorFact, ToolInfo};
use runvil_client::{
    BaseUrl, Endpoint, Gateway, GatewayClient, GatewayEndpoint, SecretString, with_fact,
};
use runvil_journal::JournalError;
use sha2::{Digest as _, Sha256};
use url::Url;

use super::live::CredentialPolicy;
use super::metadata::{EndpointId, Routes, Target, conflict};
use super::plugin_sets::{HostScopeId, PluginSets};
use crate::redact::Redactor;

const MAX_PACER_LEADERS: usize = 64;

/// Process-wide shared runtime state hoisted across concurrent
/// [`crate::execute_shared`] prompt runs:
/// - Loaded Plugins and approved selections. Hosts are private unless the
///   application explicitly opens a scope with [`Self::open_host_scope`].
/// - Key-scoped `DirectClient` pacer leaders (`(host_scope, sha256(api_key))`,
///   bounded to 64 LRU entries) so concurrent runs multiplex onto one
///   `TokenRatePacer` and `reqwest::Client` pool per key.
/// - Optional loopback direct Brave Search proxy (`POST /internal/web_search`),
///   activated only for direct runs that actually have a Brave key configured.
/// - In-process active SQLite journal path guard preventing intra-process
///   lock races when two concurrent runs target the same journal file.
#[derive(Clone, Default)]
pub struct SharedRuntime {
    pub(super) plugins: Arc<PluginSets>,
    pub(super) scope: Option<Arc<HostScopeId>>,
    pub(super) credentials: Option<CredentialPolicy>,
    pacer_leaders: Arc<Mutex<LruPacerPool>>,
    direct_web_search_proxy: Option<(String, SecretString)>,
    active_journals: Arc<Mutex<HashSet<PathBuf>>>,
}

#[derive(Default)]
struct LruPacerPool {
    entries: BTreeMap<(String, [u8; 32]), DirectClient>,
    order: VecDeque<(String, [u8; 32])>,
}

impl LruPacerPool {
    fn attach(&mut self, key: (String, [u8; 32]), client: DirectClient) -> DirectClient {
        if let Some(shared) = self
            .entries
            .get(&key)
            .map(|leader| client.clone().share_pacer_from(leader))
        {
            self.touch(&key);
            return shared;
        }
        if self.entries.len() >= MAX_PACER_LEADERS
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, client.clone());
        client
    }

    fn touch(&mut self, key: &(String, [u8; 32])) {
        if let Some(pos) = self.order.iter().position(|existing| existing == key) {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
    }
}

impl fmt::Debug for SharedRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active_journals = self
            .active_journals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("SharedRuntime")
            .field("pacer_leaders", &self.pacer_leader_count())
            .field("active_journals", &active_journals)
            .field("scoped", &self.scope.is_some())
            .field(
                "has_direct_web_search_proxy",
                &self.direct_web_search_proxy.is_some(),
            )
            .finish_non_exhaustive()
    }
}

impl SharedRuntime {
    /// Creates an empty [`SharedRuntime`] pool.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures a loopback web-search proxy URL and bearer token used by
    /// direct runs that have Brave Search configured.
    #[must_use]
    pub fn with_direct_web_search_proxy(mut self, url: String, token: SecretString) -> Self {
        self.direct_web_search_proxy = Some((url, token));
        self
    }

    /// Number of distinct `(host, key_hash)` pacer leaders currently cached.
    #[must_use]
    pub fn pacer_leader_count(&self) -> usize {
        self.pacer_leaders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
    }

    pub(super) fn attach_pacer(
        &self,
        key: (String, [u8; 32]),
        client: DirectClient,
    ) -> DirectClient {
        self.pacer_leaders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .attach(key, client)
    }

    pub(super) fn direct_web_search_proxy(&self) -> Option<(&str, &SecretString)> {
        // A job can opt out even when the daemon can read saved credentials.
        // The shared proxy resolves keys using the daemon-wide policy.
        if self
            .credentials
            .as_ref()
            .is_some_and(|policy| policy.no_keyring)
        {
            return None;
        }
        self.direct_web_search_proxy
            .as_ref()
            .map(|(url, tok)| (url.as_str(), tok))
    }

    pub(super) fn acquire_journal_path(
        &self,
        path: &Path,
    ) -> Result<JournalPathGuard, JournalError> {
        if path.as_os_str() == ":memory:" {
            return Ok(JournalPathGuard {
                set: Arc::clone(&self.active_journals),
                key: None,
            });
        }
        let key = normalize_journal_key(path);
        let mut guard = self
            .active_journals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !guard.insert(key.clone()) {
            return Err(JournalError::InUse);
        }
        Ok(JournalPathGuard {
            set: Arc::clone(&self.active_journals),
            key: Some(key),
        })
    }
}

pub(super) struct JournalPathGuard {
    set: Arc<Mutex<HashSet<PathBuf>>>,
    key: Option<PathBuf>,
}

impl Drop for JournalPathGuard {
    fn drop(&mut self) {
        if let Some(ref key) = self.key {
            let mut guard = self.set.lock().unwrap_or_else(PoisonError::into_inner);
            guard.remove(key);
        }
    }
}

fn normalize_journal_key(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

const MODEL_RECEIVE_TIMEOUT: Duration = Duration::from_secs(300);
const MODEL_MAX_RESPONSE_BYTES: NonZeroU64 = {
    let Some(bytes) = NonZeroU64::new(16 * 1024 * 1024) else {
        panic!("16 MiB response cap is non-zero");
    };
    bytes
};

/// Model routing, role bindings, and web-search configuration supplied by the caller.
#[derive(Clone, Default, PartialEq)]
pub struct ModelOptions {
    /// Run with [`OfflineBroker`] (zero model calls).
    pub offline: bool,
    /// Explicit `--model` override (`<provider>/<model>` or gateway model id).
    pub model: Option<String>,
    /// Explicit `--role` CLI overrides (`role_name -> <provider>/<model>` or gateway model).
    pub role_models: BTreeMap<String, String>,
    /// Stored role bindings from the credential store (`role_name -> <provider>/<model>`).
    pub stored_role_models: BTreeMap<String, String>,
    /// Explicit `--gateway-url` override.
    pub gateway_url: Option<String>,
    /// Stored custom gateway URL override from the credential store.
    pub stored_gateway_url: Option<String>,
    /// Explicit `--gateway-key` bearer token override.
    pub gateway_key: Option<String>,
    /// Explicit `--brave-key` override for direct Brave Search.
    pub brave_key: Option<String>,
    /// Configured Brave API root, independent of the daemon's loopback proxy.
    pub stored_brave_url: Option<String>,
    /// Explicit `--search-rps` positive finite rate limit override.
    pub search_rps: Option<f64>,
    /// Resolved direct routes, selected by the first segment of a model slug.
    pub endpoints: Vec<Endpoint>,
    /// Routes that must fail locally instead of falling back to another server.
    pub invalid_endpoint_urls: Vec<String>,
}

impl fmt::Debug for ModelOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelOptions")
            .field("offline", &self.offline)
            .field("explicit_model", &self.model.is_some())
            .field("roles", &self.role_models.len())
            .field("stored_roles", &self.stored_role_models.len())
            .field("endpoints", &self.endpoints.len())
            .field("search_rps", &self.search_rps)
            .finish_non_exhaustive()
    }
}

impl ModelOptions {
    pub(super) fn brave_url(&self) -> Option<String> {
        non_empty_env("BRAVE_SEARCH_BASE_URL").or_else(|| self.stored_brave_url.clone())
    }
}

#[derive(Debug)]
struct ConfiguredGatewayBroker(GatewayClient);

#[derive(Debug)]
struct DirectEntry {
    broker: DirectBroker,
    key_env: String,
    slug: String,
    target: Target,
}

/// Multi-provider direct broker routing each `Chat` round to its bound
/// `<provider>/<model>` client while sharing `TokenRatePacer` across identical
/// `(service_host, sha256(api_key))` credentials and isolating distinct keys.
#[derive(Debug)]
struct CompositeDirectBroker {
    by_model: BTreeMap<ModelId, DirectEntry>,
}

impl CompositeDirectBroker {
    fn tag_error(error: Error, key_env: &str, slug: &str) -> Error {
        if error.code == ErrorCode::Unavailable
            && error.message.contains("did not accept the credentials")
        {
            let tagged = with_fact(error, ErrorFact::Reason, "provider_rejected_key");
            let tagged = with_fact(tagged, ErrorFact::Name, key_env);
            return with_fact(tagged, ErrorFact::Path, slug);
        }
        error
    }
}

impl InferenceBroker for CompositeDirectBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let futs: Vec<_> = self
            .by_model
            .values()
            .map(|entry| entry.broker.models())
            .collect();
        Box::pin(async move {
            let mut infos: Vec<ModelInfo> = Vec::with_capacity(futs.len());
            for fut in futs {
                let sub = fut.await?;
                for info in sub.models() {
                    if !infos.iter().any(|existing| existing.id() == info.id()) {
                        infos.push(info.clone());
                    }
                }
            }
            ModelCatalog::new(infos)
        })
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn chat(
        &self,
        binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        let Some(entry) = self.by_model.get(binding.id()) else {
            let label = format!("{}/{}", binding.id().server(), binding.id().name());
            return Box::pin(async move {
                Err(Error::specific(
                    ErrorCode::Unavailable,
                    format!("no direct provider client configured for `{label}`"),
                ))
            });
        };
        let fut = entry
            .broker
            .chat(binding, messages, tools, options, round, on_piece);
        let key_env = entry.key_env.clone();
        let slug = entry.slug.clone();
        Box::pin(async move {
            fut.await
                .map_err(|err| Self::tag_error(err, &key_env, &slug))
        })
    }
}

pub(super) struct BrokerResolution {
    pub(super) broker: Arc<dyn InferenceBroker>,
    pub(super) routes: Routes,
    pub(super) web_search: Option<WebSearchResource>,
    pub(super) selected_model: Option<ModelId>,
    pub(super) role_models: BTreeMap<ModelRole, ModelId>,
}

impl InferenceBroker for ConfiguredGatewayBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        runvil_client::InferenceBroker::models(&self.0)
    }

    fn supports_streaming(&self) -> bool {
        runvil_client::InferenceBroker::supports_streaming(&self.0)
    }

    fn chat(
        &self,
        binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        runvil_client::InferenceBroker::chat(
            &self.0, binding, messages, tools, options, round, on_piece,
        )
    }
}

pub(super) async fn resolve_broker(
    options: &ModelOptions,
    raw_model: Option<String>,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    runtime: &SharedRuntime,
) -> Result<BrokerResolution, Error> {
    let explicit_gateway_url = options
        .gateway_url
        .as_deref()
        .is_some_and(|value| !value.is_empty())
        || non_empty_env("RUNVIL_GATEWAY_URL").is_some();
    let stored_gateway_configured = options
        .stored_gateway_url
        .as_deref()
        .is_some_and(|value| !value.is_empty());
    let explicit_direct_cli = raw_model
        .as_deref()
        .is_some_and(|s| is_direct_slug(s, options))
        || options
            .role_models
            .values()
            .any(|s| is_direct_slug(s, options));
    let force_gateway = explicit_gateway_url || (stored_gateway_configured && !explicit_direct_cli);

    let cli_roles = parse_role_entries(&options.role_models)?;
    let stored_roles = parse_role_entries(&options.stored_role_models)?;

    if options.offline {
        let selected_model = raw_model.map(ModelId::gateway).transpose()?;
        let mut gw_roles = BTreeMap::new();
        for (role, raw) in &stored_roles {
            if let Ok(id) = ModelId::gateway(raw) {
                gw_roles.insert(*role, id);
            }
        }
        for (role, raw) in cli_roles {
            gw_roles.insert(role, ModelId::gateway(raw)?);
        }
        return Ok(BrokerResolution {
            broker: Arc::new(OfflineBroker) as Arc<dyn InferenceBroker>,
            routes: Routes::Offline,
            web_search: None,
            selected_model,
            role_models: gw_roles,
        });
    }

    if !force_gateway
        && let Some(direct_res) = resolve_direct_composite(
            raw_model.as_deref(),
            &cli_roles,
            &stored_roles,
            options,
            search_rps,
            redactor,
            runtime,
        )?
    {
        return Ok(direct_res);
    }

    let selected_model = raw_model.map(ModelId::gateway).transpose()?;
    let mut gw_roles = BTreeMap::new();
    for (role, raw) in stored_roles {
        if (force_gateway || !is_direct_slug(&raw, options))
            && let Ok(id) = ModelId::gateway(raw)
        {
            gw_roles.insert(role, id);
        }
    }
    for (role, raw) in cli_roles {
        gw_roles.insert(role, ModelId::gateway(raw)?);
    }
    let mut gateway = gateway_broker(options, search_rps, redactor).await?;
    gateway.selected_model = selected_model;
    gateway.role_models = gw_roles;
    Ok(gateway)
}

pub(super) async fn gateway_broker(
    options: &ModelOptions,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
) -> Result<BrokerResolution, Error> {
    let effective_gw_url = options
        .gateway_url
        .as_deref()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            options
                .stored_gateway_url
                .as_deref()
                .filter(|v| !v.is_empty())
        });
    let gateway = resolve_gateway(effective_gw_url, options.gateway_key.as_deref()).await?;
    if let Some(key) = gateway.key() {
        redactor.add_secret(key.expose_secret());
    }
    let search_resource = apply_max_rps(
        WebSearchResource::gateway(gateway.endpoint(), gateway.key().cloned()),
        search_rps,
    )?;
    let url = gateway.endpoint().url().to_owned();
    let client = gateway
        .client()
        .with_request_limits(MODEL_RECEIVE_TIMEOUT, MODEL_MAX_RESPONSE_BYTES);
    Ok(BrokerResolution {
        broker: Arc::new(ConfiguredGatewayBroker(client)),
        routes: Routes::Gateway {
            endpoint: EndpointId::new(&url)?,
        },
        web_search: Some(search_resource),
        selected_model: None,
        role_models: BTreeMap::new(),
    })
}

pub(super) fn parse_role_entries(
    raw_roles: &BTreeMap<String, String>,
) -> Result<Vec<(ModelRole, String)>, Error> {
    let mut out = Vec::with_capacity(raw_roles.len());
    for (role_str, target) in raw_roles {
        let trimmed_target = target.trim();
        if trimmed_target.is_empty() {
            continue;
        }
        let Some(role) = ModelRole::ALL
            .into_iter()
            .find(|r| r.as_str().eq_ignore_ascii_case(role_str.trim()))
        else {
            let err = Error::setup(
                "provider_config",
                format!(
                    "unknown model role `{role_str}` (expected default, strong, small, fast, or creative)"
                ),
            )
            .with_prose(ErrorCode::InvalidValue.prose());
            return Err(with_fact(err, ErrorFact::Reason, "provider_config"));
        };
        out.push((role, trimmed_target.to_owned()));
    }
    Ok(out)
}

fn resolve_direct_composite(
    raw_model: Option<&str>,
    cli_roles: &[(ModelRole, String)],
    stored_roles: &[(ModelRole, String)],
    options: &ModelOptions,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    runtime: &SharedRuntime,
) -> Result<Option<BrokerResolution>, Error> {
    let primary_is_direct = raw_model.is_some_and(|s| is_direct_slug(s, options));
    let cli_role_is_direct = cli_roles.iter().any(|(_, s)| is_direct_slug(s, options));
    let stored_role_is_direct = stored_roles.iter().any(|(_, s)| is_direct_slug(s, options));
    if !primary_is_direct && !cli_role_is_direct && !stored_role_is_direct {
        return Ok(None);
    }

    let mut by_model: BTreeMap<ModelId, DirectEntry> = BTreeMap::new();
    let mut register_slug = |slug: &str| -> Result<ModelId, Error> {
        let built = build_single_direct_client(slug, options, redactor)?;
        let id = built.client.model_id().clone();
        let target = Target::new(&built.client, slug)?;
        if let Some(prior) = by_model.get(&id) {
            if prior.target != target {
                return Err(conflict(
                    "multiple deployments share the same model identity",
                ));
            }
        } else {
            by_model.insert(id.clone(), built.into_entry(slug, target, runtime));
        }
        Ok(id)
    };

    let selected_model = match raw_model {
        Some(slug) => Some(register_slug(slug)?),
        None => None,
    };

    let mut role_models = BTreeMap::new();
    let mut stored_fallback_err: Option<Error> = None;
    for (role, slug) in stored_roles {
        if cli_roles.iter().any(|(r, _)| r == role) || !is_direct_slug(slug, options) {
            continue;
        }
        match register_slug(slug) {
            Ok(id) => {
                role_models.insert(*role, id);
            }
            Err(err) => {
                // An unavailable optional role may be unused. The default
                // and ambiguous routes must not fall through to another ID.
                if *role == ModelRole::Default
                    || err
                        .facts
                        .get(&ErrorFact::Reason)
                        .is_some_and(|r| r == "replay_route")
                {
                    return Err(err);
                }
                stored_fallback_err.get_or_insert(err);
            }
        }
    }
    for (role, slug) in cli_roles {
        let id = register_slug(slug)?;
        role_models.insert(*role, id);
    }

    if selected_model.is_none() && role_models.is_empty() {
        if let Some(err) = stored_fallback_err {
            return Err(err);
        }
        return Ok(None);
    }

    let web_search = direct_search(options, search_rps, redactor, runtime)?;
    let brave = web_search
        .as_ref()
        .map(|_| EndpointId::brave(options))
        .transpose()?;
    Ok(Some(BrokerResolution {
        web_search,
        routes: Routes::Direct {
            targets: by_model
                .values()
                .map(|entry| entry.target.clone())
                .collect(),
            brave,
        },
        broker: Arc::new(CompositeDirectBroker { by_model }),
        selected_model,
        role_models,
    }))
}

pub(super) fn direct_search(
    options: &ModelOptions,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    runtime: &SharedRuntime,
) -> Result<Option<WebSearchResource>, Error> {
    let mut web_search = resolve_brave_web_search_with(
        options.brave_key.as_deref(),
        search_rps,
        redactor,
        |name| match name {
            "BRAVE_SEARCH_BASE_URL" => options.brave_url(),
            _ => non_empty_env(name),
        },
    )?;
    if web_search.is_some()
        && let Some((proxy_url, proxy_token)) = runtime.direct_web_search_proxy()
    {
        redactor.add_secret(proxy_token.expose_secret());
        web_search = Some(
            WebSearchResource::gateway_url(proxy_url, Some(proxy_token.clone()))
                .map_err(|err| with_fact(err, ErrorFact::Reason, "plugin_resources"))?,
        );
    }

    Ok(web_search)
}

pub(super) fn direct_parts(slug: &str) -> Option<(&str, &str)> {
    let (id, model) = slug.trim().split_once('/')?;
    let model = model.trim();
    (!model.is_empty()).then_some((canonical_server(id.trim()), model))
}

fn canonical_server(id: &str) -> &str {
    runvil_keys::catalog()
        .iter()
        .find(|entry| {
            entry
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(id))
        })
        .map_or(id, |entry| entry.id.as_str())
}

fn is_direct_slug(slug: &str, options: &ModelOptions) -> bool {
    direct_parts(slug).is_some_and(|(id, _)| {
        options
            .endpoints
            .iter()
            .any(|ep| canonical_server(ep.id()).eq_ignore_ascii_case(id))
            || options
                .invalid_endpoint_urls
                .iter()
                .any(|bad| canonical_server(bad).eq_ignore_ascii_case(id))
            || harness_client::provider_by_name(id).is_some()
    })
}

struct BuiltDirectClient {
    client: DirectClient,
    key_env: String,
    pacer_key: (String, [u8; 32]),
}

impl BuiltDirectClient {
    fn into_entry(self, slug: &str, target: Target, runtime: &SharedRuntime) -> DirectEntry {
        DirectEntry {
            broker: DirectBroker::new(runtime.attach_pacer(self.pacer_key, self.client)),
            key_env: self.key_env,
            slug: slug.to_owned(),
            target,
        }
    }
}

pub(super) fn pinned_direct(
    target: &Target,
    options: &ModelOptions,
    redactor: &mut Redactor,
    runtime: &SharedRuntime,
) -> Result<Arc<dyn InferenceBroker>, Error> {
    let slug = target.slug()?;
    let built = build_single_direct_client(&slug, options, redactor)?;
    if Target::new(&built.client, &slug)? != *target {
        return Err(conflict(
            "direct endpoint, provider, dialect or deployment changed",
        ));
    }
    let id = built.client.model_id().clone();
    let entry = built.into_entry(&slug, target.clone(), runtime);
    Ok(Arc::new(CompositeDirectBroker {
        by_model: BTreeMap::from([(id, entry)]),
    }))
}

fn build_single_direct_client(
    slug: &str,
    options: &ModelOptions,
    redactor: &mut Redactor,
) -> Result<BuiltDirectClient, Error> {
    let (endpoint, upstream) = resolve_endpoint(options, slug)?;
    let key_env = endpoint.provider().key_env.clone();
    let url = endpoint.base_url().url().to_owned();
    let scope = pacer_host_scope(&url, endpoint.id());
    let key_hash = endpoint.key().map_or([0; 32], |key| {
        redactor.add_secret(key.expose_secret());
        Sha256::digest(key.expose_secret().as_bytes()).into()
    });
    let client = DirectClient::from_endpoint(endpoint, upstream)
        .map(|c| c.with_request_limits(MODEL_RECEIVE_TIMEOUT, MODEL_MAX_RESPONSE_BYTES))
        .map_err(|err| with_fact(err, ErrorFact::Reason, "provider_config"))?;
    Ok(BuiltDirectClient {
        client,
        key_env,
        pacer_key: (scope, key_hash),
    })
}

fn pacer_host_scope(base_url: &str, fallback_provider: &str) -> String {
    let Ok(parsed) = Url::parse(base_url) else {
        return fallback_provider.to_owned();
    };
    let Some(host) = parsed.host_str() else {
        return fallback_provider.to_owned();
    };
    let lower = host.to_ascii_lowercase();
    if lower.ends_with(".api.runpod.ai") {
        return String::from("api.runpod.ai");
    }
    match parsed.port() {
        Some(port) => format!("{lower}:{port}"),
        None => lower,
    }
}

pub(super) fn resolve_endpoint<'a>(
    options: &ModelOptions,
    slug: &'a str,
) -> Result<(Endpoint, &'a str), Error> {
    let (id, upstream_raw) = direct_parts(slug)
        .ok_or_else(|| Error::setup("provider_config", "expected an endpoint/model slug"))?;
    if options
        .invalid_endpoint_urls
        .iter()
        .any(|bad| canonical_server(bad).eq_ignore_ascii_case(id))
    {
        return Err(Error::setup(
            "provider_config",
            format!("invalid base URL for endpoint `{id}`"),
        ));
    }
    let mut matches = options
        .endpoints
        .iter()
        .filter(|ep| canonical_server(ep.id()).eq_ignore_ascii_case(id));
    let endpoint = if let Some(ep) = matches.next() {
        if matches.next().is_some() {
            return Err(conflict(
                "multiple endpoints share a provider name or alias",
            ));
        }
        ep.clone()
    } else if let Some(spec) = harness_client::provider_by_name(id) {
        // Standalone callers can supply just a built-in slug and an environment key.
        let key = non_empty_env(&spec.key_env)
            .map(SecretString::new)
            .transpose()?;
        Endpoint::from_provider(spec, key)?
    } else {
        return Err(Error::setup(
            "provider_config",
            format!("unknown direct model `{slug}`"),
        ));
    };
    if endpoint.key().is_none() && !endpoint.base_url().is_loopback() {
        let key_env = &endpoint.provider().key_env;
        let err = Error::setup(
            "provider_auth",
            format!(
                "direct model `{slug}` requires `{key_env}` in the environment or credential store"
            ),
        )
        .with_prose("The model backend credentials are not configured.");
        let err = with_fact(err, ErrorFact::Name, key_env.as_str());
        return Err(with_fact(err, ErrorFact::Path, slug));
    }
    if endpoint.provider().name == "runpod"
        && endpoint.base_url().url() == "https://api.runpod.ai/v2"
    {
        let Some((endpoint_id, model_name)) = upstream_raw.split_once('/') else {
            let err = Error::setup(
                "provider_config",
                format!(
                    "`{slug}` requires either a configured RunPod Base URL (in `runvil login` or `RUNPOD_BASE_URL`) or `runpod/<ENDPOINT_ID>/<MODEL>`"
                ),
            )
            .with_prose("The model backend endpoint URL is incomplete.");
            return Err(with_fact(err, ErrorFact::Reason, "provider_config"));
        };
        let ep = endpoint_id.trim();
        let mdl = model_name.trim();
        if ep.is_empty() || mdl.is_empty() {
            let err = Error::setup(
                "provider_config",
                format!(
                    "invalid RunPod model slug `{slug}` (expected `runpod/<ENDPOINT_ID>/<MODEL>`)"
                ),
            )
            .with_prose("The model backend endpoint URL is incomplete.");
            return Err(with_fact(err, ErrorFact::Reason, "provider_config"));
        }
        let url = BaseUrl::new(&format!("https://api.runpod.ai/v2/{ep}/openai/v1"))?;
        let route = Endpoint::new(
            endpoint.id(),
            Arc::clone(endpoint.provider()),
            url,
            endpoint.key().cloned(),
        )?;
        return Ok((route, mdl));
    }
    Ok((endpoint, upstream_raw))
}

pub(super) fn resolve_search_rps(cli_rps: Option<f64>) -> Result<Option<f64>, Error> {
    resolve_search_rps_with(cli_rps, non_empty_env)
}

pub(super) fn resolve_search_rps_with(
    cli_rps: Option<f64>,
    read_env: impl Fn(&str) -> Option<String>,
) -> Result<Option<f64>, Error> {
    if let Some(rps) = cli_rps {
        RateLimit::per_second(rps).map_err(|mut err| {
            err.message =
                format!("invalid --search-rps value: {rps:?} (must be a positive finite number)");
            with_fact(err, ErrorFact::Reason, "cli_search_rps")
        })?;
        return Ok(Some(rps));
    }
    let Some(raw) = read_env("RUNVIL_SEARCH_RPS") else {
        return Ok(None);
    };
    let Ok(rps) = raw.parse::<f64>() else {
        return Err(env_rps_error(format!(
            "invalid RUNVIL_SEARCH_RPS value: {raw:?} (must be a positive finite number)"
        )));
    };
    if !rps.is_finite() {
        return Err(env_rps_error(format!(
            "invalid RUNVIL_SEARCH_RPS value: {raw:?} (must be a positive finite number)"
        )));
    }
    if rps <= 0.0 {
        return Err(env_rps_error(format!(
            "RUNVIL_SEARCH_RPS must be greater than 0, got {raw:?}"
        )));
    }
    RateLimit::per_second(rps).map_err(|mut err| {
        err.message = format!("RUNVIL_SEARCH_RPS value out of range: {raw:?}");
        with_fact(err, ErrorFact::Reason, "env_search_rps")
    })?;
    Ok(Some(rps))
}

fn env_rps_error(message: String) -> Error {
    Error::setup("env_search_rps", message).with_prose(ErrorCode::InvalidValue.prose())
}

pub(super) fn resolve_brave_web_search_with(
    cli_brave_key: Option<&str>,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    read_env: impl Fn(&str) -> Option<String>,
) -> Result<Option<WebSearchResource>, Error> {
    let raw_key = match cli_brave_key {
        Some(key) => Some(key.to_owned()),
        None => read_env("BRAVE_API_KEY"),
    };
    let Some(raw_key) = raw_key else {
        return Ok(None);
    };
    let secret = SecretString::new(raw_key)
        .map_err(|err| with_fact(err, ErrorFact::Reason, "brave_auth"))?;
    redactor.add_secret(secret.expose_secret());
    let mut resource = WebSearchResource::brave(secret);
    if let Some(base_url) = read_env("BRAVE_SEARCH_BASE_URL") {
        resource = resource.with_base_url(&base_url).map_err(|mut err| {
            err.message = format!("invalid BRAVE_SEARCH_BASE_URL: {}", err.message);
            let err = with_fact(err, ErrorFact::Name, DEFAULT_BRAVE_BASE_URL);
            with_fact(err, ErrorFact::Reason, "brave_base_url")
        })?;
    }
    apply_max_rps(resource, search_rps).map(Some)
}

fn apply_max_rps(
    resource: WebSearchResource,
    search_rps: Option<f64>,
) -> Result<WebSearchResource, Error> {
    let Some(rps) = search_rps else {
        return Ok(resource);
    };
    resource
        .with_max_rps(rps)
        .map_err(|err| with_fact(err, ErrorFact::Reason, "cli_search_rps"))
}

async fn resolve_gateway(cli_url: Option<&str>, cli_key: Option<&str>) -> Result<Gateway, Error> {
    let url = cli_url
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_env("RUNVIL_GATEWAY_URL"));
    let explicit_cli_key = cli_key.is_some();
    let key = cli_key
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_env("RUNVIL_GATEWAY_API_KEY"));

    if let Some(url) = url {
        let endpoint = GatewayEndpoint::new(&url)
            .map_err(|err| with_fact(err, ErrorFact::Reason, "gateway_url"))?;
        return match key {
            Some(raw_key) => {
                let secret = SecretString::new(raw_key)
                    .map_err(|err| with_fact(err, ErrorFact::Reason, "gateway_empty_key"))?;
                Ok(Gateway::new(endpoint).with_key(secret))
            }
            None if endpoint.is_loopback() => Ok(Gateway::new(endpoint)),
            None => Err(Error::setup(
                "gateway_missing_key",
                "non-loopback Gateway URL requires an API key, but neither `--gateway-key` nor `RUNVIL_GATEWAY_API_KEY` is set",
            )
            .with_prose("The model backend requires credentials for non-local connections.")),
        };
    }

    if explicit_cli_key {
        return Err(Error::setup(
            "gateway_key_without_url",
            "`--gateway-key` is set, but neither `--gateway-url` nor `RUNVIL_GATEWAY_URL` is set",
        )
        .with_prose("A gateway key was supplied without a gateway URL."));
    }

    let join_res = tokio::task::spawn_blocking(Gateway::find).await;
    match join_res {
        Ok(Ok(gateway)) => Ok(gateway),
        Ok(Err(err)) => Err(with_fact(err, ErrorFact::Reason, "gateway_discovery_file")),
        Err(join_err) => {
            let err = Error::specific(
                ErrorCode::Unavailable,
                format!("gateway discovery task failed: {join_err}"),
            );
            Err(with_fact(err, ErrorFact::Reason, "gateway_discovery_task"))
        }
    }
}

pub(super) fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}
