//! Per-run live services. Only the Driver decides if a request is live.

mod continuation;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use harness_client::WebSearchResource;
use runvil::effect::Round;
use runvil::harness::{
    HostResources, InferenceBroker, LiveServices, LiveTarget, PieceSink, RunModels,
};
use runvil::model::{Completion, CompletionOptions, Message, ModelBinding, ModelCatalog, ModelId};
use runvil::vfs::{AcquireContext, ExecId, RealBackend, Vfs, VfsAccess, VfsError, VfsRef};
use runvil::{BoxFuture, Error, ErrorCode, ErrorFact, ToolInfo};
use runvil_client::with_fact;
use runvil_keys::KeyStore;
use tokio::sync::OnceCell;

use self::continuation::Continuation;
use super::broker::{self, BrokerResolution};
use super::metadata::{EndpointId, Routes, conflict};
use super::{ExecEnv, ModelOptions, Redactor, SharedRuntime};

#[derive(Clone)]
pub(super) struct CredentialPolicy {
    pub(super) no_keyring: bool,
    vault: Option<PathBuf>,
}

impl SharedRuntime {
    /// Configure the credential source for jobs on this clone. Opening the
    /// store is deferred until a fresh catalog or a live service needs it.
    #[must_use]
    pub fn with_run_credentials(mut self, no_keyring: bool, vault: Option<PathBuf>) -> Self {
        self.credentials = Some(CredentialPolicy { no_keyring, vault });
        self
    }

    pub(super) fn credential_mode(&self) -> &'static str {
        match &self.credentials {
            None => "provided",
            Some(policy) if policy.no_keyring => "environment",
            Some(policy) if policy.vault.is_some() => "vault",
            Some(_) => "default",
        }
    }

    async fn resolve_options(
        &self,
        mut options: ModelOptions,
        mut redactor: Redactor,
    ) -> Result<ModelOptions, Error> {
        let Some(policy) = self.credentials.clone().filter(|_| !options.offline) else {
            return Ok(options);
        };
        tokio::task::spawn_blocking(move || {
            let store = if policy.no_keyring {
                KeyStore::in_memory()
            } else if let Some(dir) = policy.vault {
                KeyStore::open_vault_only(dir)
            } else {
                KeyStore::open_default()
            };
            options
                .resolve_credentials(&store, policy.no_keyring)
                .map_err(|err| with_fact(err, ErrorFact::Reason, "credential_store"))?;
            options.add_secrets(&mut redactor);
            Ok(options)
        })
        .await
        .map_err(|_| Error::specific(ErrorCode::Internal, "credential lookup task failed"))?
    }
}

pub(super) struct Routing {
    pub(super) resolved: BrokerResolution,
    pub(super) services: Option<Arc<Services>>,
    pub(super) search_rps: Option<f64>,
}

impl Routing {
    pub(super) async fn new(env: &mut ExecEnv) -> Result<Self, Error> {
        let runtime = &env.hooks.runtime;
        if let Some(pinned) = &env.jstate.pinned {
            let options = &env.request.model;
            let (routes, selected_model) = Routes::restore(&pinned.agent, &pinned.models, options)?;
            let search_rps = options
                .search_rps
                .or_else(|| pinned.agent["activation"]["search_rps"].as_f64());
            let continuation = Continuation::for_run(env, &pinned.roster).await?;
            let services = Arc::new(Services::new(
                runtime.clone(),
                options.clone(),
                env.redactor.clone(),
                routes.clone(),
                search_rps,
                &pinned.models,
                continuation,
            ));
            return Ok(Self {
                resolved: BrokerResolution {
                    broker: services.clone(),
                    routes,
                    web_search: None,
                    selected_model,
                    role_models: BTreeMap::new(),
                },
                services: Some(services),
                search_rps,
            });
        }
        let search_rps = broker::resolve_search_rps(env.request.model.search_rps)?;
        env.request.model = runtime
            .resolve_options(std::mem::take(&mut env.request.model), env.redactor.clone())
            .await?;
        let resolved = broker::resolve_broker(
            &env.request.model,
            env.assets.raw_model.take(),
            search_rps,
            &mut env.redactor,
            runtime,
        )
        .await?;
        Ok(Self {
            resolved,
            services: None,
            search_rps,
        })
    }

    pub(super) fn resources(&self) -> Result<HostResources, Error> {
        let services = self.services.clone();
        let current = self.resolved.web_search.clone();
        let mut resources = HostResources::new();
        harness_client::provide_web_search(&mut resources, move || {
            if let Some(live) = &services {
                live.search.get()?.as_ref().ok().cloned()
            } else {
                current.clone()
            }
        })
        .map_err(|err| with_fact(err, ErrorFact::Reason, "plugin_resources"))?;
        Ok(resources)
    }
}

type BrokerSlot = OnceCell<Result<Arc<dyn InferenceBroker>, Error>>;

pub(super) struct Services {
    runtime: SharedRuntime,
    options: ModelOptions,
    redactor: Redactor,
    routes: Routes,
    search_rps: Option<f64>,
    credentials: OnceCell<Result<ModelOptions, Error>>,
    gateway: OnceCell<Result<BrokerResolution, Error>>,
    models: BTreeMap<ModelId, BrokerSlot>,
    search: OnceCell<Result<WebSearchResource, Error>>,
    continuation: Continuation,
}

impl Services {
    fn new(
        runtime: SharedRuntime,
        options: ModelOptions,
        redactor: Redactor,
        routes: Routes,
        search_rps: Option<f64>,
        models: &RunModels,
        continuation: Continuation,
    ) -> Self {
        Self {
            runtime,
            options,
            redactor,
            routes,
            search_rps,
            credentials: OnceCell::new(),
            gateway: OnceCell::new(),
            models: models
                .1
                .models()
                .iter()
                .map(|m| (m.id().clone(), OnceCell::new()))
                .collect(),
            search: OnceCell::new(),
            continuation,
        }
    }

    async fn credentials(&self) -> Result<&ModelOptions, Error> {
        self.credentials
            .get_or_init(|| {
                self.runtime
                    .resolve_options(self.options.clone(), self.redactor.clone())
            })
            .await
            .as_ref()
            .map_err(Clone::clone)
    }

    async fn gateway(&self, endpoint: &EndpointId) -> Result<&BrokerResolution, Error> {
        self.gateway
            .get_or_init(|| async {
                let options = self.credentials().await?;
                let mut redactor = self.redactor.clone();
                let resolved =
                    broker::gateway_broker(options, self.search_rps, &mut redactor).await?;
                let Routes::Gateway { endpoint: active } = &resolved.routes else {
                    return Err(conflict("expected a Gateway"));
                };
                if active != endpoint {
                    return Err(conflict("current Gateway is not the recorded deployment"));
                }
                Ok(resolved)
            })
            .await
            .as_ref()
            .map_err(Clone::clone)
    }

    async fn model(&self, id: &ModelId) -> Result<Arc<dyn InferenceBroker>, Error> {
        if self.options.offline {
            return Err(Error::unavailable());
        }
        match &self.routes {
            Routes::Offline => Err(Error::unavailable()),
            Routes::Gateway { endpoint } => Ok(self.gateway(endpoint).await?.broker.clone()),
            Routes::Direct { targets, .. } => {
                let target = targets
                    .iter()
                    .find(|t| t.matches(id))
                    .ok_or_else(|| conflict("unrecorded direct model"))?;
                broker::pinned_direct(
                    target,
                    self.credentials().await?,
                    &mut self.redactor.clone(),
                    &self.runtime,
                )
            }
        }
    }

    async fn web_search(&self) -> Result<WebSearchResource, Error> {
        if self.options.offline {
            return Err(Error::unavailable());
        }
        let resource = match &self.routes {
            Routes::Offline | Routes::Direct { brave: None, .. } => None,
            Routes::Gateway { endpoint } => self.gateway(endpoint).await?.web_search.clone(),
            Routes::Direct {
                brave: Some(endpoint),
                ..
            } => {
                let options = self.credentials().await?;
                if EndpointId::brave(options)? != *endpoint {
                    return Err(conflict("web search endpoint changed"));
                }
                broker::direct_search(
                    options,
                    self.search_rps,
                    &mut self.redactor.clone(),
                    &self.runtime,
                )?
            }
        };
        resource.ok_or_else(Error::unavailable)
    }
}

impl LiveServices for Services {
    fn prepare_render(&self, packs: &[runvil::packs::PackId]) -> Result<(), Error> {
        self.continuation.check(packs)
    }

    fn prepare<'a>(&'a self, target: LiveTarget<'a>) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            match target {
                LiveTarget::Model(id) => {
                    let slot = self
                        .models
                        .get(id)
                        .ok_or_else(|| conflict("unrecorded model"))?;
                    slot.get_or_init(|| self.model(id))
                        .await
                        .as_ref()
                        .map_err(Clone::clone)?;
                }
                LiveTarget::Tool(tool) => {
                    self.continuation.check(&[tool.pack()])?;
                    if tool.to_string() == "web/search" {
                        self.search
                            .get_or_init(|| self.web_search())
                            .await
                            .as_ref()
                            .map_err(Clone::clone)?;
                    }
                }
            }
            Ok(())
        })
    }
}

// A pinned run restores its catalog from history. Asking for a live catalog
// could change the selected model before the first recorded effect.
impl InferenceBroker for Services {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        Box::pin(async { Err(conflict("the recorded catalog was not restored")) })
    }

    fn supports_streaming(&self) -> bool {
        !self.options.offline && !matches!(self.routes, Routes::Offline)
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
        let Some(Ok(broker)) = self.models.get(binding.id()).and_then(OnceCell::get) else {
            return Box::pin(async { Err(conflict("live model was not prepared")) });
        };
        broker.chat(binding, messages, tools, options, round, on_piece)
    }
}

/// Router acquires the mount only for a real operation, not when creating
/// the Engine's access handle or replaying a recorded file receipt.
struct Workdir {
    path: Option<PathBuf>,
    backend: Option<RealBackend>,
}

impl Vfs for Workdir {
    fn acquire(&mut self, cx: &AcquireContext) -> Result<Box<dyn VfsAccess>, VfsError> {
        if let Some(backend) = &mut self.backend {
            return backend.acquire(cx);
        }
        let path = self.path.as_ref().ok_or_else(|| VfsError::Backend {
            message: "supply a workdir to continue live file operations".into(),
        })?;
        self.backend.insert(RealBackend::rooted(path)?).acquire(cx)
    }

    fn release(&mut self, id: ExecId) -> Result<(), VfsError> {
        self.backend
            .as_mut()
            .map_or(Ok(()), |backend| backend.release(id))
    }
}

pub(super) fn vfs(env: &ExecEnv) -> Result<VfsRef, Error> {
    let path = &env.request.workdir;
    if let Some(parent) = &env.jstate.pinned
        && (path.is_some() || parent.agent["policy"]["vfs"] == "workdir")
    {
        return Ok(VfsRef::builder()
            .mount(
                "/",
                Workdir {
                    path: path.clone(),
                    backend: None,
                },
            )
            .build());
    }
    super::build_vfs(path.as_deref())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use runvil::ToolId;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::trace::{TraceRecorder, TraceRunHeader, TraceTarget};

    #[tokio::test]
    async fn only_authorized_live_requests_open_the_vault_and_update_existing_observers() {
        let dir = TempDir::new().unwrap();
        let store = KeyStore::open_vault_only(dir.path().into());
        let secret = "late-bound-canary";
        store
            .upsert_custom_endpoint(
                "local-test",
                "Test",
                "http://localhost:9988/v1",
                runvil_keys::CustomDialect::OpenAi,
                Some(secret),
            )
            .unwrap();
        let redactor = Redactor::default();
        let path = dir.path().join("trace.jsonl");
        let trace = TraceRecorder::open(
            &TraceTarget::File(path.clone()),
            redactor.clone(),
            TraceRunHeader {
                prompt: "test.md".into(),
                gateway_url: None,
                offline: false,
                plugins: vec![],
            },
        )
        .unwrap();
        let url = "http://localhost:9987/v1";
        let services = Services::new(
            SharedRuntime::new().with_run_credentials(false, Some(dir.path().into())),
            ModelOptions {
                gateway_url: Some(url.into()),
                ..Default::default()
            },
            redactor.clone(),
            Routes::Gateway {
                endpoint: EndpointId::new(url).unwrap(),
            },
            None,
            &(BTreeMap::new(), ModelCatalog::empty()),
            Continuation::default(),
        );
        let foreign = ModelId::gateway("not-in-catalog").unwrap();
        let local = ToolId::parse("std/read").unwrap();
        let web = ToolId::parse("web/search").unwrap();
        assert!(services.models().await.is_err());
        assert!(services.prepare(LiveTarget::Model(&foreign)).await.is_err());
        services.prepare(LiveTarget::Tool(&local)).await.unwrap();
        assert!(!services.credentials.initialized());
        assert_eq!(redactor.redact_str(secret), secret);
        let (a, b) = tokio::join!(
            services.prepare(LiveTarget::Tool(&web)),
            services.prepare(LiveTarget::Tool(&web))
        );
        a.unwrap();
        b.unwrap();
        assert!(services.credentials.initialized());
        assert_eq!(
            redactor.redact_json(&json!({"msg": secret}))["msg"],
            "[REDACTED]"
        );
        trace.emit_prompt_parsed("test.md", secret, 0).unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("[REDACTED]") && !text.contains(secret));
    }
}
