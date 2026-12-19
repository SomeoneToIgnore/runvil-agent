use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use harness_client::{
    ALL_PROVIDERS, DirectBroker, DirectClient, GatewayBroker, TokioTimer,
    provide_gateway_resources, resolve_model_slug,
};
use runvil::effect::Round;
use runvil::harness::{HostResources, InferenceBroker, PieceSink, PluginSource, RunRecorder};
use runvil::model::{Completion, CompletionOptions, Message, ModelBinding, ModelCatalog, ModelId};
use runvil::vfs::{RealBackend, VfsRef};
use runvil::{
    BoxFuture, Error, ErrorCode, ErrorFact, Harness, Host, PromptFinder, RunSetup, ToolInfo,
};
use runvil_client::{Gateway, GatewayClient, GatewayEndpoint, SecretString};
use serde_json::Value;

use crate::args;
use crate::cli::{InputArg, PluginArg, TraceTarget};
use crate::diagnostics::{
    Diagnostic, EXIT_CANCELED, EXIT_GATEWAY, EXIT_PLUGIN, EXIT_RUNTIME, EXIT_USAGE_OR_CHECK,
    ErrorContext, ErrorStage,
};
use crate::plugins::{
    DiscoveredPlugins, PluginFinder, PluginSearchConfig, PluginTier, default_system_plugin_dir,
    default_user_plugin_dir,
};
use crate::prompts::{AgentPromptFinder, PromptDiscovery};
use crate::redact::Redactor;
use crate::trace::{NoopRecorder, TraceRecorder, TraceRunHeader};

const CANCEL_GRACE_WINDOW: Duration = Duration::from_secs(2);
const DROP_GRACE_WINDOW: Duration = Duration::from_millis(250);

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct RunConfig {
    pub prompt: PathBuf,
    pub input: Option<InputArg>,
    pub output: Option<PathBuf>,
    pub include_dirs: Vec<PathBuf>,
    pub plugins: Vec<PluginArg>,
    pub no_user_plugins: bool,
    pub no_system_plugins: bool,
    pub no_default_plugins: bool,
    pub check: bool,
    pub offline: bool,
    pub trace: Option<TraceTarget>,
    pub workdir: Option<PathBuf>,
    pub gateway_url: Option<String>,
    pub gateway_key: Option<String>,
    pub model: Option<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RunOutcome {
    CheckPassed {
        prompt_name: String,
        included_prompts: usize,
        plugins_loaded: usize,
        warnings: Vec<String>,
    },
    Completed {
        output: Option<String>,
        warnings: Vec<String>,
    },
}

#[derive(Debug)]
pub struct RunFailure {
    pub diagnostic: Diagnostic,
    pub redactor: Redactor,
}

enum CancelCause {
    Timeout(u64),
    Signal(&'static str),
}

struct ResolvedGateway {
    endpoint: GatewayEndpoint,
    api_key: Option<SecretString>,
}

struct KeylessGatewayBroker(GatewayClient);

struct LoadedPluginInfo {
    name: String,
    version: String,
    source: PluginSource,
}

pub async fn execute(config: RunConfig) -> Result<RunOutcome, RunFailure> {
    let mut redactor = initial_redactor(config.gateway_key.as_deref());

    let discovery = AgentPromptFinder::discover(&config.prompt, &config.include_dirs).map_err(
        |diagnostic| RunFailure {
            diagnostic,
            redactor: redactor.clone(),
        },
    )?;

    let mut cli_plugin_dirs = Vec::new();
    let mut cli_plugin_files = Vec::new();
    for plugin in &config.plugins {
        match plugin {
            PluginArg::Dir(dir) => cli_plugin_dirs.push(dir.clone()),
            PluginArg::File(path) => cli_plugin_files.push(path.clone()),
        }
    }

    let discovered_plugins = PluginFinder::new(PluginSearchConfig {
        prompt_dir: discovery.prompt_dir.clone(),
        cli_dirs: cli_plugin_dirs,
        cli_files: cli_plugin_files,
        user_dir: default_user_plugin_dir(),
        system_dir: default_system_plugin_dir(),
        allow_user_dir: !config.no_user_plugins && !config.no_default_plugins,
        allow_system_dir: !config.no_system_plugins && !config.no_default_plugins,
        allow_builtins: !config.no_default_plugins,
    })
    .discover()
    .map_err(|diagnostic| RunFailure {
        diagnostic,
        redactor: redactor.clone(),
    })?;

    let mut warnings = discovery.warnings.clone();
    warnings.extend(discovered_plugins.warnings.clone());

    let gateway_cell = Arc::new(OnceLock::<(GatewayEndpoint, SecretString)>::new());
    let resources =
        build_resources(Arc::clone(&gateway_cell)).map_err(|diagnostic| RunFailure {
            diagnostic,
            redactor: redactor.clone(),
        })?;

    let step_tiers = discovered_plugins
        .files
        .iter()
        .map(|file| Some(file.tier))
        .collect::<Vec<_>>();
    let searched_plugin_dirs = discovered_plugins.searched_dirs.clone();
    let finder = Arc::clone(&discovery.finder);
    let host = tokio::task::spawn_blocking(move || {
        build_host(finder, resources, &discovered_plugins)
    })
    .await
    .map_err(|error| RunFailure {
        diagnostic: Diagnostic::new(
            EXIT_RUNTIME,
            "host.init_failed",
            format!("host initialization failed: {error}"),
            "Retry the command; if the failure persists, inspect the loaded plugins with `--plugins-dir` or `--plugin`.",
        ),
        redactor: redactor.clone(),
    })?;

    let (active_plugins, shadow_warnings) = match inspect_plugin_reports(
        &host,
        &step_tiers,
        &discovery,
        &searched_plugin_dirs,
        config.offline,
    ) {
        Ok(result) => result,
        Err(diagnostic) => {
            let _ = tokio::task::spawn_blocking(move || drop(host)).await;
            return Err(RunFailure {
                diagnostic,
                redactor,
            });
        }
    };
    warnings.extend(shadow_warnings);

    let installed_packs = collect_pack_fqns(&host);
    let parse_host = Arc::clone(&host);
    let parse_name = discovery.entry_name.clone();
    let parsed_result = tokio::task::spawn_blocking(move || parse_host.parse(&parse_name))
        .await
        .map_err(|error| RunFailure {
            diagnostic: Diagnostic::new(
                EXIT_RUNTIME,
                "host.parse_failed",
                format!("prompt parse task failed: {error}"),
                "Re-run with `--check` to inspect prompt parse diagnostics.",
            ),
            redactor: redactor.clone(),
        })?;

    let prompt_paths = discovery.finder.prompt_paths();
    let parsed = match parsed_result {
        Ok(prompt) => prompt,
        Err(error) => {
            let ctx = ErrorContext {
                prompt_display: discovery.prompt_display.clone(),
                prompt_paths: &prompt_paths,
                searched_dirs: &discovery.searched_dirs,
                searched_plugin_dirs: &searched_plugin_dirs,
                installed_packs: &installed_packs,
                offline: config.offline,
                stage: ErrorStage::Parse,
            };
            let diagnostic = Diagnostic::from_runvil_error(&error, &ctx);
            let _ = tokio::task::spawn_blocking(move || drop(host)).await;
            return Err(RunFailure {
                diagnostic,
                redactor,
            });
        }
    };

    let included_prompts = parsed.linked().count();
    let plugins_loaded = active_plugins.len();

    let validate_when_omitted = !config.check;
    let args_json =
        match args::resolve_args(&parsed, config.input.as_ref(), validate_when_omitted, None) {
            Ok(args_json) => args_json,
            Err(diagnostic) => {
                let _ = tokio::task::spawn_blocking(move || drop(host)).await;
                return Err(RunFailure {
                    diagnostic,
                    redactor,
                });
            }
        };

    if config.check {
        let _ = tokio::task::spawn_blocking(move || drop(host)).await;
        return Ok(RunOutcome::CheckPassed {
            prompt_name: discovery.entry_name,
            included_prompts,
            plugins_loaded,
            warnings,
        });
    }

    let vfs = match build_vfs(config.workdir.as_deref()) {
        Ok(vfs) => vfs,
        Err(diagnostic) => {
            let _ = tokio::task::spawn_blocking(move || drop(host)).await;
            return Err(RunFailure {
                diagnostic,
                redactor,
            });
        }
    };

    let raw_model = config.model.or_else(|| non_empty_env("RUNVIL_MODEL"));
    let explicit_gateway_url = config
        .gateway_url
        .as_deref()
        .is_some_and(|value| !value.is_empty())
        || non_empty_env("RUNVIL_GATEWAY_URL").is_some();

    let (broker, selected_model, gateway_url) = if config.offline {
        let selected = match raw_model {
            Some(model_name) => match ModelId::gateway(model_name) {
                Ok(id) => Some(id),
                Err(error) => {
                    let ctx = ErrorContext {
                        prompt_display: discovery.prompt_display.clone(),
                        prompt_paths: &prompt_paths,
                        searched_dirs: &discovery.searched_dirs,
                        searched_plugin_dirs: &searched_plugin_dirs,
                        installed_packs: &installed_packs,
                        offline: config.offline,
                        stage: ErrorStage::Parse,
                    };
                    let diagnostic = Diagnostic::from_runvil_error(&error, &ctx);
                    let _ = tokio::task::spawn_blocking(move || drop(host)).await;
                    return Err(RunFailure {
                        diagnostic,
                        redactor,
                    });
                }
            },
            None => None,
        };
        (
            Arc::new(runvil::harness::OfflineBroker) as Arc<dyn InferenceBroker>,
            selected,
            None,
        )
    } else if !explicit_gateway_url
        && let Some(slug) = raw_model.as_deref()
        && let Some((spec, upstream)) = resolve_model_slug(slug)
    {
        let client = match resolve_direct_provider(spec, upstream, slug) {
            Ok(client) => client,
            Err(diagnostic) => {
                let _ = tokio::task::spawn_blocking(move || drop(host)).await;
                return Err(RunFailure {
                    diagnostic,
                    redactor,
                });
            }
        };
        let model_id = client.model_id().clone();
        let broker: Arc<dyn InferenceBroker> = Arc::new(DirectBroker::new(client));
        (broker, Some(model_id), Some(spec.base_url.to_owned()))
    } else {
        let selected = match raw_model {
            Some(model_name) => match ModelId::gateway(model_name) {
                Ok(id) => Some(id),
                Err(error) => {
                    let ctx = ErrorContext {
                        prompt_display: discovery.prompt_display.clone(),
                        prompt_paths: &prompt_paths,
                        searched_dirs: &discovery.searched_dirs,
                        searched_plugin_dirs: &searched_plugin_dirs,
                        installed_packs: &installed_packs,
                        offline: config.offline,
                        stage: ErrorStage::Parse,
                    };
                    let diagnostic = Diagnostic::from_runvil_error(&error, &ctx);
                    let _ = tokio::task::spawn_blocking(move || drop(host)).await;
                    return Err(RunFailure {
                        diagnostic,
                        redactor,
                    });
                }
            },
            None => None,
        };
        let resolved =
            match resolve_gateway(config.gateway_url.as_deref(), config.gateway_key.as_deref())
                .await
            {
                Ok(resolved) => resolved,
                Err(diagnostic) => {
                    let _ = tokio::task::spawn_blocking(move || drop(host)).await;
                    return Err(RunFailure {
                        diagnostic,
                        redactor,
                    });
                }
            };
        if let Some(key) = &resolved.api_key {
            redactor.add_secret(key.expose_secret());
            let _ = gateway_cell.set((resolved.endpoint.clone(), key.clone()));
        }
        let url = resolved.endpoint.url().to_owned();
        let broker: Arc<dyn InferenceBroker> = match &resolved.api_key {
            Some(key) => Arc::new(GatewayBroker::new(resolved.endpoint.clone(), key.clone())),
            None => Arc::new(KeylessGatewayBroker(GatewayClient::keyless(
                resolved.endpoint.clone(),
            ))),
        };
        (broker, selected, Some(url))
    };

    let plugin_labels = active_plugins
        .iter()
        .map(|plugin| format!("{}@{}", plugin.name, plugin.version))
        .collect::<Vec<_>>();
    let trace_recorder = match &config.trace {
        Some(target) => {
            let header = TraceRunHeader {
                prompt: discovery.prompt_display.clone(),
                gateway_url,
                offline: config.offline,
                plugins: plugin_labels,
            };
            let recorder = match TraceRecorder::open(target, redactor.clone(), header) {
                Ok(recorder) => recorder,
                Err(diagnostic) => {
                    let _ = tokio::task::spawn_blocking(move || drop(host)).await;
                    return Err(RunFailure {
                        diagnostic,
                        redactor,
                    });
                }
            };
            for plugin in &active_plugins {
                if let Err(diagnostic) =
                    recorder.emit_plugin_loaded(&plugin.name, &plugin.version, &plugin.source)
                {
                    let _ = tokio::task::spawn_blocking(move || drop(host)).await;
                    return Err(RunFailure {
                        diagnostic,
                        redactor,
                    });
                }
            }
            if let Err(diagnostic) = recorder.emit_prompt_parsed(
                &discovery.prompt_display,
                parsed.frontmatter().name(),
                included_prompts,
            ) {
                let _ = tokio::task::spawn_blocking(move || drop(host)).await;
                return Err(RunFailure {
                    diagnostic,
                    redactor,
                });
            }
            Some(Arc::new(recorder))
        }
        None => None,
    };

    let recorder: Arc<dyn RunRecorder> = match &trace_recorder {
        Some(recorder) => Arc::clone(recorder) as Arc<dyn RunRecorder>,
        None => Arc::new(NoopRecorder::new()),
    };

    let mut setup = RunSetup::new(recorder, broker, TokioTimer)
        .args(args_json)
        .vfs(vfs);
    if let Some(model_id) = selected_model {
        setup = setup.selected_model(model_id);
    }

    let harness = Harness::new(Arc::clone(&host), parsed, setup);
    let control = harness.control();
    let mut run_future = Box::pin(harness.run());

    let cancel_cause = drive_with_limits(
        &mut run_future,
        &control,
        config.timeout_secs.map(Duration::from_secs),
    )
    .await;

    let report_result = match cancel_cause {
        Ok(report) => report,
        Err(cause) => {
            let grace = tokio::time::timeout(CANCEL_GRACE_WINDOW, &mut run_future).await;
            drop(run_future);
            if let Some(recorder) = &trace_recorder {
                let reason = match cause {
                    CancelCause::Timeout(_) => "timeout",
                    CancelCause::Signal(name) => name,
                };
                recorder.emit_forced_cancel(reason);
            }
            if grace.is_ok() {
                let _ = tokio::task::spawn_blocking(move || drop(host)).await;
            } else {
                let _ = tokio::time::timeout(
                    DROP_GRACE_WINDOW,
                    tokio::task::spawn_blocking(move || drop(host)),
                )
                .await;
            }
            return Err(RunFailure {
                diagnostic: cancel_diagnostic(cause),
                redactor,
            });
        }
    };

    drop(run_future);
    let _ = tokio::task::spawn_blocking(move || drop(host)).await;

    let runtime_ctx = ErrorContext {
        prompt_display: discovery.prompt_display,
        prompt_paths: &prompt_paths,
        searched_dirs: &discovery.searched_dirs,
        searched_plugin_dirs: &searched_plugin_dirs,
        installed_packs: &installed_packs,
        offline: config.offline,
        stage: ErrorStage::Runtime,
    };

    let report = report_result.map_err(|error| RunFailure {
        diagnostic: Diagnostic::from_runvil_error(&error, &runtime_ctx),
        redactor: redactor.clone(),
    })?;

    let output = report.result.map_err(|error| RunFailure {
        diagnostic: Diagnostic::from_runvil_error(&error, &runtime_ctx),
        redactor: redactor.clone(),
    })?;

    if let Some(output_path) = &config.output {
        write_output_atomic(output_path, &output).map_err(|diagnostic| RunFailure {
            diagnostic,
            redactor: redactor.clone(),
        })?;
        return Ok(RunOutcome::Completed {
            output: None,
            warnings,
        });
    }

    Ok(RunOutcome::Completed {
        output: Some(output),
        warnings,
    })
}

impl InferenceBroker for KeylessGatewayBroker {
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

fn resolve_direct_provider(
    spec: &'static harness_client::ProviderSpec,
    upstream: &str,
    slug: &str,
) -> Result<DirectClient, Diagnostic> {
    let Some(raw_key) = non_empty_env(spec.key_env) else {
        return Err(Diagnostic::new(
            EXIT_GATEWAY,
            "provider.auth_failed",
            format!(
                "direct provider model `{slug}` requires `{}` in the environment",
                spec.key_env
            ),
            format!(
                "Set `{}` in the environment to call `{slug}` directly, or pass `--gateway-url` / `RUNVIL_GATEWAY_URL` to route through a Runvil Gateway.",
                spec.key_env
            ),
        ));
    };
    let secret = SecretString::new(raw_key).map_err(|error| {
        Diagnostic::new(
            EXIT_GATEWAY,
            "provider.auth_failed",
            error.message,
            format!("Set `{}` to a non-empty API key.", spec.key_env),
        )
    })?;
    DirectClient::new(spec, upstream, secret).map_err(|error| {
        Diagnostic::new(
            EXIT_GATEWAY,
            "provider.config",
            error.message,
            "Pass a valid `<provider>/<model>` slug such as `anthropic/claude-sonnet-4-5`, or pass `--gateway-url` to route through a Runvil Gateway.",
        )
    })
}

fn initial_redactor(cli_key: Option<&str>) -> Redactor {
    let mut secrets = Vec::new();
    if let Some(key) = cli_key {
        secrets.push(key.to_owned());
    }
    if let Some(env_key) = non_empty_env("RUNVIL_GATEWAY_API_KEY") {
        secrets.push(env_key);
    }
    for spec in ALL_PROVIDERS {
        if let Some(provider_key) = non_empty_env(spec.key_env) {
            secrets.push(provider_key);
        }
    }
    Redactor::new(secrets)
}

async fn resolve_gateway(
    cli_url: Option<&str>,
    cli_key: Option<&str>,
) -> Result<ResolvedGateway, Diagnostic> {
    let url = cli_url
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
        .or_else(|| non_empty_env("RUNVIL_GATEWAY_URL"));
    let explicit_cli_key = cli_key.is_some();
    let key = cli_key
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
        .or_else(|| non_empty_env("RUNVIL_GATEWAY_API_KEY"));

    if let Some(url) = url {
        let endpoint = GatewayEndpoint::new(&url).map_err(|error| {
            Diagnostic::new(
                EXIT_GATEWAY,
                "gateway.config",
                error.message,
                "Set `--gateway-url` or `RUNVIL_GATEWAY_URL` to a valid http(s) Gateway API root URL such as `http://127.0.0.1:8189/v1`.",
            )
        })?;

        let api_key = match key {
            Some(raw_key) => Some(SecretString::new(raw_key).map_err(|error| {
                Diagnostic::new(
                    EXIT_GATEWAY,
                    "gateway.auth_failed",
                    error.message,
                    "Set `RUNVIL_GATEWAY_API_KEY` or `--gateway-key` to a non-empty bearer token.",
                )
            })?),
            None if endpoint.is_loopback() => None,
            None => {
                return Err(Diagnostic::new(
                    EXIT_GATEWAY,
                    "gateway.auth_failed",
                    "non-loopback Gateway URL requires an API key, but neither `--gateway-key` nor `RUNVIL_GATEWAY_API_KEY` is set",
                    "Set `RUNVIL_GATEWAY_API_KEY` in the environment (preferred) or pass `--gateway-key <KEY>`.",
                ));
            }
        };

        return Ok(ResolvedGateway { endpoint, api_key });
    }

    if explicit_cli_key {
        return Err(Diagnostic::new(
            EXIT_GATEWAY,
            "gateway.config",
            "`--gateway-key` is set, but neither `--gateway-url` nor `RUNVIL_GATEWAY_URL` is set",
            "Pass `--gateway-url <URL>` or set `RUNVIL_GATEWAY_URL`, or omit `--gateway-key` to use local `gateway.json` discovery.",
        ));
    }

    let discovered = tokio::task::spawn_blocking(Gateway::find)
        .await
        .map_err(|error| {
            Diagnostic::new(
                EXIT_GATEWAY,
                "gateway.discovery_failed",
                format!("gateway discovery task failed: {error}"),
                "Pass `--model <provider>/<model>` (such as `anthropic/claude-sonnet-4-5`) with its API key env var, start Runvil Gateway locally, set `RUNVIL_GATEWAY_URL` / `--gateway-url`, or pass `--offline` for model-free prompts.",
            )
        })?
        .map_err(|error| {
            Diagnostic::new(
                EXIT_GATEWAY,
                "gateway.discovery_failed",
                error.message,
                "Pass `--model <provider>/<model>` with its API key env var, start Runvil Gateway so `<home>/.runvil/run/gateway.json` is live, set `RUNVIL_GATEWAY_URL` / `--gateway-url`, or pass `--offline` for model-free prompts.",
            )
        })?;

    Ok(ResolvedGateway {
        endpoint: discovered.endpoint().clone(),
        api_key: discovered.key().cloned(),
    })
}

fn build_resources(
    gateway_cell: Arc<OnceLock<(GatewayEndpoint, SecretString)>>,
) -> Result<HostResources, Diagnostic> {
    let mut resources = HostResources::new();
    provide_gateway_resources(&mut resources, move || gateway_cell.get().cloned()).map_err(
        |error| {
            Diagnostic::new(
                EXIT_PLUGIN,
                "plugin.resources_failed",
                error.message,
                "Check Gateway configuration and plugin resource bindings.",
            )
        },
    )?;
    Ok(resources)
}

fn build_host(
    prompts: Arc<AgentPromptFinder>,
    resources: HostResources,
    discovered: &DiscoveredPlugins,
) -> Arc<Host> {
    let mut builder = Host::builder(prompts as Arc<dyn PromptFinder>).with_resources(resources);
    for file in &discovered.files {
        builder = builder.with_plugin_file(&file.path);
    }
    if discovered.load_builtins {
        builder = builder
            .with_plugin(runvil_plugin_sdk::entry::<std_plugin::Std>)
            .with_plugin(runvil_plugin_sdk::entry::<web_plugin::Web>)
            .with_plugin(runvil_plugin_sdk::entry::<urls_plugin::Urls>)
            .with_plugin(runvil_plugin_sdk::entry::<bashkit_plugin::Bashkit>);
    }
    builder.build()
}

fn inspect_plugin_reports(
    host: &Host,
    step_tiers: &[Option<PluginTier>],
    discovery: &PromptDiscovery,
    searched_plugin_dirs: &[PathBuf],
    offline: bool,
) -> Result<(Vec<LoadedPluginInfo>, Vec<String>), Diagnostic> {
    let mut active_plugins = Vec::new();
    let mut fatal_failures = Vec::new();
    let mut warnings = Vec::new();
    let mut plugin_tiers = BTreeMap::<String, PluginTier>::new();

    for (index, report) in host.plugin_reports().iter().enumerate() {
        let step_tier = step_tiers.get(index).copied().flatten();
        let mut shadowed = false;

        for failure in report.failures() {
            let is_pack_conflict = failure.code == ErrorCode::PluginLoadFailed
                && failure
                    .facts
                    .get(&ErrorFact::Reason)
                    .and_then(Value::as_str)
                    == Some("pack");

            let is_builtin_shadow = step_tier.is_none() && is_pack_conflict;
            let is_lower_tier_shadow = step_tier.is_some_and(|tier| {
                is_pack_conflict
                    && report.plugins().iter().any(|plugin| {
                        plugin_tiers
                            .get(plugin.name())
                            .is_some_and(|winner_tier| *winner_tier < tier)
                    })
            });

            if is_builtin_shadow {
                shadowed = true;
            } else if is_lower_tier_shadow {
                shadowed = true;
                if let Some(plugin) = report.plugins().first() {
                    warnings.push(format!(
                        "shadowed duplicate plugin {:?} from lower-priority search tier",
                        plugin.name(),
                    ));
                }
            } else {
                fatal_failures.push(failure);
            }
        }

        if !shadowed {
            for plugin in report.plugins() {
                if let Some(tier) = step_tier {
                    plugin_tiers.entry(plugin.name().to_owned()).or_insert(tier);
                }
                active_plugins.push(LoadedPluginInfo {
                    name: plugin.name().to_owned(),
                    version: plugin.version().to_owned(),
                    source: plugin.source().clone(),
                });
            }
        }
    }

    let Some(first) = fatal_failures.first().copied() else {
        return Ok((active_plugins, warnings));
    };

    let prompt_paths = discovery.finder.prompt_paths();
    let installed_packs = collect_pack_fqns(host);
    let ctx = ErrorContext {
        prompt_display: discovery.prompt_display.clone(),
        prompt_paths: &prompt_paths,
        searched_dirs: &discovery.searched_dirs,
        searched_plugin_dirs,
        installed_packs: &installed_packs,
        offline,
        stage: ErrorStage::Plugin,
    };
    let mut diagnostic = Diagnostic::from_runvil_error(first, &ctx);
    if let Some(path) = first.facts.get(&ErrorFact::Path).and_then(Value::as_str) {
        diagnostic = diagnostic.with_note("plugin", path);
    }
    for extra in fatal_failures.iter().skip(1) {
        diagnostic = diagnostic.with_note("additional_plugin_error", extra.message.clone());
    }
    Err(diagnostic)
}

fn collect_pack_fqns(host: &Host) -> Vec<String> {
    host.packs()
        .map(|pack| pack.fqn.to_owned())
        .collect::<Vec<_>>()
}

fn build_vfs(workdir: Option<&Path>) -> Result<VfsRef, Diagnostic> {
    let Some(workdir) = workdir else {
        return Ok(VfsRef::default());
    };
    let backend = RealBackend::rooted(workdir).map_err(|error| {
        Diagnostic::new(
            EXIT_USAGE_OR_CHECK,
            "cli.workdir_invalid",
            format!("invalid --workdir {workdir:?}: {error}"),
            "Pass an existing directory path to `--workdir` or omit `--workdir` to use the isolated memory filesystem.",
        )
        .with_fact("path", Value::from(workdir.to_string_lossy().into_owned()))
    })?;
    Ok(VfsRef::builder().mount("/", backend).build())
}

async fn drive_with_limits<F, T>(
    run_future: &mut std::pin::Pin<Box<F>>,
    control: &runvil::RunControl,
    timeout: Option<Duration>,
) -> Result<T, CancelCause>
where
    F: std::future::Future<Output = T>,
{
    let timeout_secs = timeout.map(|duration| duration.as_secs()).unwrap_or(0);
    let sleep = async {
        match timeout {
            Some(duration) => tokio::time::sleep(duration).await,
            None => std::future::pending::<()>().await,
        }
    };

    tokio::select! {
        biased;
        result = &mut *run_future => Ok(result),
        () = sleep => {
            control.cancel();
            Err(CancelCause::Timeout(timeout_secs))
        }
        signal = shutdown_signal() => {
            control.cancel();
            Err(CancelCause::Signal(signal))
        }
    }
}

async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigterm = signal(SignalKind::terminate()).ok();
        let sigterm_future = async {
            match sigterm.as_mut() {
                Some(sig) => {
                    sig.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT",
            () = sigterm_future => "SIGTERM",
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "SIGINT"
    }
}

fn cancel_diagnostic(cause: CancelCause) -> Diagnostic {
    match cause {
        CancelCause::Timeout(seconds) => Diagnostic::new(
            EXIT_CANCELED,
            "run.timeout",
            format!("run exceeded wall-clock timeout of {seconds}s and was canceled"),
            "Increase `--timeout <SECONDS>`, simplify the prompt workflow, or inspect `--trace` to find the slow step.",
        )
        .with_fact("timeout_seconds", Value::from(seconds)),
        CancelCause::Signal(signal_name) => Diagnostic::new(
            EXIT_CANCELED,
            "run.canceled",
            format!("run canceled by {signal_name}"),
            "Inspect `--trace` for partial progress up to cancellation.",
        )
        .with_fact("signal", Value::from(signal_name)),
    }
}

fn write_output_atomic(path: &Path, content: &str) -> Result<(), Diagnostic> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| {
        Diagnostic::new(
            EXIT_RUNTIME,
            "output.io_error",
            format!("cannot create output directory {parent:?}: {error}"),
            format!("Verify write permissions for output directory {parent:?}."),
        )
    })?;

    let (temp_path, mut file) = create_temp_file_in(parent).map_err(|error| {
        Diagnostic::new(
            EXIT_RUNTIME,
            "output.io_error",
            format!("cannot create temporary file in {parent:?}: {error}"),
            format!("Verify write permissions and free space in {parent:?}."),
        )
    })?;

    let write_result = (|| -> io::Result<()> {
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(Diagnostic::new(
            EXIT_RUNTIME,
            "output.io_error",
            format!("cannot write output file {path:?}: {error}"),
            format!("Verify disk space and write permissions for {path:?}."),
        ));
    }

    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(Diagnostic::new(
            EXIT_RUNTIME,
            "output.io_error",
            format!("cannot move temporary file into {path:?}: {error}"),
            format!("Verify {path:?} is not a directory and its parent directory is writable."),
        ));
    }

    Ok(())
}

fn create_temp_file_in(parent: &Path) -> io::Result<(PathBuf, fs::File)> {
    let pid = process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".runvil-agent-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary output file",
    ))
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use serde_json::json;

    use super::*;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    #[tokio::test]
    async fn runs_model_free_prompt_with_inline_input_and_check_mode() {
        let dir = temp_dir("text-check");
        let prompt = dir.join("diligence.md");
        fs::write(
            &prompt,
            "---\nname: diligence\ndescription: Echo input\nrunvil: 0\n---\n\n## Answer\n\n```lua\nreturn 'Target: ' .. args.text\n```\n",
        )
        .unwrap();

        let checked = execute(RunConfig {
            prompt: prompt.clone(),
            input: Some(InputArg::Inline(String::from("Alphabet Inc."))),
            output: None,
            include_dirs: Vec::new(),
            plugins: Vec::new(),
            no_user_plugins: true,
            no_system_plugins: true,
            no_default_plugins: false,
            check: true,
            offline: false,
            trace: None,
            workdir: None,
            gateway_url: None,
            gateway_key: None,
            model: None,
            timeout_secs: None,
        })
        .await
        .unwrap();

        assert_eq!(
            checked,
            RunOutcome::CheckPassed {
                prompt_name: String::from("diligence.md"),
                included_prompts: 0,
                plugins_loaded: 4,
                warnings: Vec::new(),
            }
        );

        let ran = execute(RunConfig {
            prompt,
            input: Some(InputArg::Inline(String::from("Alphabet Inc."))),
            output: None,
            include_dirs: Vec::new(),
            plugins: Vec::new(),
            no_user_plugins: true,
            no_system_plugins: true,
            no_default_plugins: false,
            check: false,
            offline: true,
            trace: None,
            workdir: None,
            gateway_url: None,
            gateway_key: None,
            model: None,
            timeout_secs: None,
        })
        .await
        .unwrap();

        assert_eq!(
            ran,
            RunOutcome::Completed {
                output: Some(String::from("Target: Alphabet Inc.")),
                warnings: Vec::new(),
            }
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn resolves_include_dirs_in_cli_priority_order_with_duplicate_warning() {
        let dir = temp_dir("include-order");
        let entry_dir = dir.join("entry");
        let first_inc = dir.join("inc1");
        let second_inc = dir.join("inc2");
        fs::create_dir_all(&entry_dir).unwrap();
        fs::create_dir_all(&first_inc).unwrap();
        fs::create_dir_all(&second_inc).unwrap();

        fs::write(
            first_inc.join("worker.md"),
            "---\nname: worker\ndescription: First\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'from-first'\n```\n",
        )
        .unwrap();
        fs::write(
            second_inc.join("worker.md"),
            "---\nname: worker\ndescription: Second\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'from-second'\n```\n",
        )
        .unwrap();
        let main = entry_dir.join("main.md");
        fs::write(
            &main,
            "---\nname: main\ndescription: Main\nrunvil: 0\nprompts: [worker.md]\n---\n\n## Run\n\n```lua\nreturn execute('worker.md', {})\n```\n",
        )
        .unwrap();

        let outcome = execute(RunConfig {
            prompt: main,
            input: None,
            output: None,
            include_dirs: vec![first_inc.clone(), second_inc.clone()],
            plugins: Vec::new(),
            no_user_plugins: true,
            no_system_plugins: true,
            no_default_plugins: false,
            check: false,
            offline: true,
            trace: None,
            workdir: None,
            gateway_url: None,
            gateway_key: None,
            model: None,
            timeout_secs: None,
        })
        .await
        .unwrap();

        let RunOutcome::Completed { output, warnings } = outcome else {
            panic!("expected Completed");
        };
        assert_eq!(output, Some(String::from("from-first")));
        assert_eq!(
            warnings,
            vec![format!(
                "duplicate prompt \"worker.md\" found in {}; using {}",
                second_inc.to_string_lossy(),
                first_inc.to_string_lossy(),
            )]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn streams_redacted_jsonl_trace_and_writes_output_atomically() {
        let dir = temp_dir("trace-and-atomic-out");
        let workdir = dir.join("work");
        fs::create_dir_all(&workdir).unwrap();
        fs::write(workdir.join("note.txt"), "hello world").unwrap();

        let prompt = dir.join("main.md");
        fs::write(
            &prompt,
            "---\nname: main\ndescription: Uses plugins\nrunvil: 0\nuses: [std, urls, bash]\n---\n\n## Run\n\n```lua\nlocal parsed = urls.parse('https://abc.xyz/investor')\nlocal text = tools.call('std/read', { path = '/note.txt' })\nlocal sh = tools.call('bash/shell', { command = 'printf super-secret-key-xyz' })\nreturn parsed.host .. '|' .. text .. '|' .. (sh:find('super-secret', 1, true) and 'ok' or 'no')\n```\n",
        )
        .unwrap();

        let out_path = dir.join("out/report.md");
        let trace_path = dir.join("traces/run.jsonl");

        let outcome = execute(RunConfig {
            prompt,
            input: None,
            output: Some(out_path.clone()),
            include_dirs: Vec::new(),
            plugins: Vec::new(),
            no_user_plugins: true,
            no_system_plugins: true,
            no_default_plugins: false,
            check: false,
            offline: true,
            trace: Some(TraceTarget::File(trace_path.clone())),
            workdir: Some(workdir),
            gateway_url: None,
            gateway_key: Some(String::from("super-secret-key-xyz")),
            model: None,
            timeout_secs: None,
        })
        .await
        .unwrap();

        assert_eq!(
            outcome,
            RunOutcome::Completed {
                output: None,
                warnings: Vec::new(),
            }
        );
        assert_eq!(
            fs::read_to_string(&out_path).unwrap(),
            "abc.xyz|hello world|ok"
        );

        let trace_text = fs::read_to_string(&trace_path).unwrap();
        assert!(!trace_text.contains("super-secret-key-xyz"), "{trace_text}");

        let records = trace_text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(records.first().unwrap()["kind"], json!("plugin_loaded"));
        assert_eq!(records.last().unwrap()["kind"], json!("run_end"));
        assert_eq!(
            records.last().unwrap()["payload"]["status"],
            json!("succeeded")
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn explicit_plugin_failure_exits_with_plugin_code() {
        let dir = temp_dir("plugin-fail");
        let prompt = dir.join("p.md");
        fs::write(
            &prompt,
            "---\nname: p\ndescription: P\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
        )
        .unwrap();

        let err = execute(RunConfig {
            prompt,
            input: None,
            output: None,
            include_dirs: Vec::new(),
            plugins: vec![PluginArg::File(dir.join("missing_plugin.dylib"))],
            no_user_plugins: true,
            no_system_plugins: true,
            no_default_plugins: false,
            check: true,
            offline: false,
            trace: None,
            workdir: None,
            gateway_url: None,
            gateway_key: None,
            model: None,
            timeout_secs: None,
        })
        .await
        .err()
        .unwrap();

        assert_eq!(err.diagnostic.exit_code(), EXIT_PLUGIN);
        assert_eq!(err.diagnostic.code(), "plugin.load_failed");

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn direct_provider_slug_without_api_key_reports_clear_auth_diagnostic() {
        let dir = temp_dir("direct-missing-key");
        let prompt = dir.join("ask.md");
        fs::write(
            &prompt,
            "---\nname: ask\ndescription: Ask\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
        )
        .unwrap();

        let (spec, upstream) = resolve_model_slug("stepfun/step-2").expect("stepfun spec");
        if env::var_os(spec.key_env).is_none() {
            let diag = resolve_direct_provider(spec, upstream, "stepfun/step-2")
                .expect_err("missing STEPFUN_API_KEY should return diagnostic");
            assert_eq!(diag.exit_code(), EXIT_GATEWAY);
            assert_eq!(diag.code(), "provider.auth_failed");
            assert!(diag.message().contains(spec.key_env));
        }

        fs::remove_dir_all(dir).unwrap();
    }

    fn temp_dir(label: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("runvil-agent-{label}-{}-{id}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
