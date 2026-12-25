//! Agent-owned launch facts. Archived endpoint identities are comparisons,
//! never connection strings, credentials or Plugin search paths.

use std::fmt::Write as _;

use harness_client::{DEFAULT_BRAVE_BASE_URL, Dialect};
use runvil::Error;
use runvil::harness::RunModels;
use runvil::model::ModelId;
use runvil_client::{BaseUrl, Endpoint};
use runvil_journal::StopCondition;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use url::Url;

use super::broker::{self, ModelOptions};
use super::{ExecEnv, InputSource, TraceTarget};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EndpointId {
    origin: String,
    route_id: String,
}

impl EndpointId {
    pub(super) fn new(url: &str) -> Result<Self, Error> {
        let parsed = Url::parse(url).map_err(|_| conflict("invalid endpoint URL"))?;
        let mut route_id = String::with_capacity(64);
        for byte in Sha256::digest(parsed.as_str().as_bytes()) {
            let _ = write!(route_id, "{byte:02x}");
        }
        Ok(Self {
            origin: parsed.origin().ascii_serialization(),
            // Path segments can be private. Still distinguish deployments
            // sharing the same origin, even on keyless local servers.
            route_id,
        })
    }

    pub(super) fn brave(options: &ModelOptions) -> Result<Self, Error> {
        let base = options
            .stored_brave_url
            .as_deref()
            .unwrap_or(DEFAULT_BRAVE_BASE_URL);
        let url = BaseUrl::new(base)?;
        Self::new(url.url())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Target {
    server: String,
    model: String,
    provider: String,
    dialect: Dialect,
    endpoint: EndpointId,
    deployment: Option<String>,
}

impl Target {
    pub(super) fn new(slug: &str, id: &ModelId, endpoint: &Endpoint) -> Result<Self, Error> {
        let (_, raw) = broker::direct_parts(slug).ok_or_else(|| conflict("invalid slug"))?;
        let deployment = (raw != id.name())
            .then(|| raw.split_once('/').map(|(name, _)| name.trim().to_owned()))
            .flatten();
        Ok(Self {
            server: id.server().to_owned(),
            model: id.name().to_owned(),
            provider: endpoint.provider().name.clone(),
            dialect: endpoint.dialect(),
            endpoint: EndpointId::new(endpoint.base_url().url())?,
            deployment,
        })
    }

    pub(super) fn matches(&self, id: &ModelId) -> bool {
        self.server == id.server() && self.model == id.name()
    }

    fn upstream(&self) -> String {
        self.deployment.as_ref().map_or_else(
            || self.model.clone(),
            |name| format!("{name}/{}", self.model),
        )
    }

    pub(super) fn slug(&self) -> Result<String, Error> {
        if let Some(name) = &self.deployment
            && (self.provider != "runpod"
                || name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        {
            return Err(conflict("invalid deployment"));
        }
        Ok(format!("{}/{}", self.server, self.upstream()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Routes {
    Offline,
    Direct {
        targets: Vec<Target>,
        brave: Option<EndpointId>,
    },
}

fn parse_http_origin(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if host.ends_with(".api.runpod.ai") || host.ends_with(".proxy.runpod.net") {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

fn safe_provider(raw: &str) -> Option<String> {
    (!raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then(|| raw.to_owned())
}

fn safe_model(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let segments = raw.split('/').collect::<Vec<_>>();
    if segments.iter().enumerate().any(|(idx, seg)| {
        seg.is_empty()
            || matches!(*seg, "." | "..")
            || (seg.eq_ignore_ascii_case("runpod") && idx + 2 < segments.len())
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    }) {
        return None;
    }
    Some(raw.to_owned())
}

impl Target {
    pub(super) fn trace_parts(&self) -> (Option<String>, Option<String>, Option<String>) {
        let model = if self.provider.eq_ignore_ascii_case("runpod")
            && self.deployment.is_none()
            && self.model.contains('/')
        {
            None
        } else {
            safe_model(&self.model)
        };
        (
            safe_provider(&self.provider),
            model,
            parse_http_origin(&self.endpoint.origin),
        )
    }

    pub(crate) fn trace_json(&self) -> Value {
        let (provider, model, origin) = self.trace_parts();
        json!({
            "provider": provider,
            "model": model,
            "origin": origin,
        })
    }
}

pub(super) fn conflict(detail: &str) -> Error {
    Error::setup(
        "replay_route",
        format!("incompatible replay route: {detail}"),
    )
    .with_prose("Use the recorded endpoint and roles or fork at record zero to select new models.")
}

impl Routes {
    /// Trace only the origin. API path segments can contain credentials,
    /// and an archived identity is never trusted as a connection string.
    pub(super) fn trace_origin(&self) -> Option<String> {
        let endpoint = match self {
            Self::Direct { targets, .. } => &targets.first()?.endpoint,
            Self::Offline => return None,
        };
        parse_http_origin(&endpoint.origin)
    }

    pub(super) fn trace_target(
        &self,
        id: &ModelId,
    ) -> Option<(Option<String>, Option<String>, Option<String>)> {
        match self {
            Self::Offline => None,
            Self::Direct { targets, .. } => {
                let target = targets.iter().find(|t| t.matches(id))?;
                Some(target.trace_parts())
            }
        }
    }

    #[must_use]
    pub(crate) fn trace_summary(&self) -> Value {
        match self {
            Self::Offline => json!({ "route": "offline" }),
            Self::Direct { targets, .. } => {
                let items = targets.iter().map(Target::trace_json).collect::<Vec<_>>();
                json!({
                    "route": "direct",
                    "targets": items,
                })
            }
        }
    }

    pub(super) fn restore(
        agent: &Value,
        (roles, catalog): &RunModels,
        options: &ModelOptions,
    ) -> Result<(Self, Option<ModelId>), Error> {
        if agent["version"] != 1 {
            return Err(conflict("missing or unsupported Agent metadata"));
        }
        let routes: Self = serde_json::from_value(agent["routes"].clone())
            .map_err(|_| conflict("invalid saved routes"))?;
        match &routes {
            Self::Direct { targets, .. } => {
                if targets.is_empty()
                    || targets.len() != catalog.models().len()
                    || catalog.models().iter().any(|info| {
                        targets
                            .iter()
                            .filter(|target| target.matches(info.id()))
                            .count()
                            != 1
                    })
                {
                    return Err(conflict("missing or ambiguous direct deployment"));
                }
            }
            Self::Offline if !catalog.models().is_empty() => {
                return Err(conflict("invalid offline catalog"));
            }
            Self::Offline => {}
        }
        for (role, raw) in broker::parse_role_entries(&options.role_models)? {
            if !roles
                .get(&role)
                .is_some_and(|info| routes.accepts(info.id(), &raw))
            {
                return Err(conflict(&format!("{} role changed", role.as_str())));
            }
        }
        // An explicit default role may have shadowed a different selection.
        // Pass the exact requested identity to Session, which compares both
        // the original selection and the effective default before startup.
        let selected = options
            .model
            .as_ref()
            .map(|raw| {
                catalog
                    .models()
                    .iter()
                    .find(|info| routes.accepts(info.id(), raw))
                    .map(|info| info.id().clone())
                    .ok_or_else(|| conflict("model selection changed"))
            })
            .transpose()?;
        Ok((routes, selected))
    }

    fn accepts(&self, id: &ModelId, raw: &str) -> bool {
        match self {
            Self::Direct { targets, .. } => {
                broker::direct_parts(raw).is_some_and(|(server, model)| {
                    server.eq_ignore_ascii_case(id.server())
                        && targets
                            .iter()
                            .any(|target| target.matches(id) && target.upstream() == model)
                })
            }
            Self::Offline => false,
        }
    }
}

fn breakpoint(stop: &StopCondition) -> Value {
    match stop {
        StopCondition::BeforeSection { section, task_id } => {
            json!({"before": section, "task": task_id})
        }
        StopCondition::AfterSection { section, task_id } => {
            json!({"after": section, "task": task_id})
        }
        StopCondition::NextSection { task_id } => json!({"next_section": true, "task": task_id}),
        StopCondition::NextEffect { task_id } => json!({"next_effect": true, "task": task_id}),
        StopCondition::AfterRecords(n) => json!({"after_records": n}),
        _ => json!({"other": true}),
    }
}

pub(super) fn snapshot(env: &ExecEnv, routes: &Routes, search_rps: Option<f64>) -> Value {
    let req = &env.request;
    let pinned = env.jstate.pinned.is_some();
    let activated = matches!(routes, Routes::Direct { brave: Some(_), .. });
    let input = match &req.input {
        Some(InputSource::Inline(_)) => "inline",
        Some(InputSource::File(_)) => "file",
        Some(InputSource::Stdin) => "stdin",
        None if req.journal.replay.is_some() => "parent",
        None => "default",
    };
    let trace = req.trace.as_ref().map(|target| match target {
        TraceTarget::File(_) => "file",
        TraceTarget::Stderr => "stderr",
    });
    let plugins = &req.plugins;
    let workdir = req.workdir.is_some()
        || env
            .jstate
            .pinned
            .as_ref()
            .is_some_and(|parent| parent.agent["policy"]["vfs"] == "workdir");
    // Redact caller-controlled strings, not schema keys or typed route IDs.
    // A short local credential must not rewrite a child's pinned identities.
    let provenance = env.redactor.redact_json(&json!({
        "model": req.model.model,
        "roles": req.model.role_models,
        "stored_roles": req.model.stored_role_models,
    }));
    json!({
        "version": 1,
        "agent_version": env!("CARGO_PKG_VERSION"),
        "agent_built_at": crate::BUILT_AT,
        "routes": routes,
        "activation": {
            "catalog": if pinned { "recorded" } else { "fresh" },
            "credentials": env.hooks.runtime.credential_mode(),
            "offline": req.model.offline,
            "resources": if activated { vec![harness_client::WEB_SEARCH_RESOURCE] } else { vec![] },
            "search_rps": search_rps,
        },
        "provenance": {
            "prompt": if req.prompt.is_some() { "file" } else { "archive" },
            "input": input,
            "model": provenance["model"],
            "roles": provenance["roles"],
            "stored_roles": provenance["stored_roles"],
            "include_dirs": req.include_dirs.len(),
        },
        "policy": {
            "timeout_seconds": req.timeout,
            "workspace":super::workspace::grants(&req.origin),
            "vfs": if workdir { "workdir" } else { "memory" },
            "trace": trace,
            "output": if req.output.is_some() { "file" } else { "return" },
            "dump_store": req.journal.dump_store.is_some(),
            "breakpoint": req.journal.stop.as_ref().map(|stop| env.redactor.redact_json(&breakpoint(stop))),
        },
        "plugins": {
            "approvals": env.redactor.redact_json(&env.assets.plugins.approvals),
            "warnings": env.redactor.redact_json(&json!(env.assets.warnings)),
            "policy": {
                "no_user": plugins.no_user, "no_system": plugins.no_system,
                "no_default": plugins.no_default, "allowlist": plugins.files.len(),
                "directories": plugins.dirs.len(),
            },
        },
    })
}
