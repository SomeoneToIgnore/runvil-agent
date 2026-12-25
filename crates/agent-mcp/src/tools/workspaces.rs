//! Resolve a session handle before queueing. Jobs retain a clone after close.
use super::{
    Map, Path, PathBuf, ToolContext, ToolOutcome, Value, json, optional_bool, optional_path,
    optional_str, resolve_rel,
};
use agent_host::Origin;
use std::sync::PoisonError;

pub(super) fn path(ctx: &ToolContext, workdir: Option<&Path>, name: &str) -> PathBuf {
    if matches!(ctx.origin, Origin::File) {
        resolve_rel(workdir, Path::new(name))
    } else {
        PathBuf::from(name)
    }
}

fn unknown() -> ToolOutcome {
    ToolOutcome::err(
        "workspace.unknown",
        "Unknown or closed workspace for this MCP session.",
        "Open the directory with runvil_open and use its returned workspace ID.",
    )
}

pub(super) fn select(
    ctx: &ToolContext,
    name: &str,
    args: &mut Map<String, Value>,
) -> Result<Origin, ToolOutcome> {
    let bad = || {
        ToolOutcome::err(
            "cli.usage",
            "Invalid prompt selection.",
            "Pass prompt as a path, workspace with a listed prompt, or source alone for run or check. Configure Plugins and credentials at daemon startup.",
        )
    };
    if [
        "plugins_dir",
        "plugins",
        "plugin",
        "no_user_plugins",
        "no_system_plugins",
        "no_default_plugins",
    ]
    .iter()
    .any(|k| args.contains_key(*k))
        || (args.contains_key("no_keyring")
            && optional_bool(args, "no_keyring") != Some(ctx.no_keyring))
    {
        return Err(bad());
    }
    if args.contains_key("source") {
        if !matches!(name, "runvil_run" | "runvil_check")
            || ["prompt", "workspace", "include_dirs"]
                .iter()
                .any(|k| args.contains_key(*k))
        {
            return Err(bad());
        }
        let Some(Value::String(text)) = args.remove("source") else {
            return Err(bad());
        };
        args.insert("prompt".into(), json!("inline.md"));
        return Ok(Origin::Source(text));
    }
    if args.contains_key("workspace") {
        if args.contains_key("include_dirs") {
            return Err(bad());
        }
        let id = optional_str(args, "workspace").ok_or_else(bad)?;
        let session = ctx.session.as_ref().ok_or_else(unknown)?;
        let ws = session
            .workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
            .ok_or_else(unknown)?;
        if let Some(raw) = args.get("prompt") {
            let value = raw.as_str().ok_or_else(bad)?;
            if !ws.info().prompts.iter().any(|p| p == value) {
                return Err(ToolOutcome::err(
                    "workspace.prompt",
                    "Unknown workspace prompt.",
                    format!("Choose one of {}", ws.info().prompts.join(", ")),
                ));
            }
        }
        return Ok(Origin::Workspace(ws));
    }
    Ok(Origin::File)
}

pub(super) async fn handle(
    ctx: &ToolContext,
    name: &str,
    args: &Map<String, Value>,
) -> ToolOutcome {
    let Some(session) = ctx.session.as_ref() else {
        return unknown();
    };
    if args.len() != 1 {
        return ToolOutcome::err(
            "cli.usage",
            "Expected one argument.",
            "Pass directory to open or workspace to query and close.",
        );
    }
    if name == "runvil_open" {
        let Some(path) = optional_path(args, "directory") else {
            return ToolOutcome::err(
                "cli.usage",
                "Missing directory.",
                "Pass the directory of Runvil prompts.",
            );
        };
        let ws = match ctx.runtime.open_workspace(path).await {
            Ok(ws) => ws,
            Err(e) => {
                return ToolOutcome::err(
                    "workspace.open",
                    e.message,
                    "Check the directory and runvil.toml, then open again.",
                );
            }
        };
        let id = format!("ws_{:032x}", rand::random::<u128>());
        let result = json!({"workspace":id,"prompts":ws.info().prompts});
        let mut all = session
            .workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if all.len() >= 16 {
            return ToolOutcome::err(
                "workspace.limit",
                "16 workspaces already open.",
                "Release an unused workspace with runvil_close.",
            );
        }
        all.insert(id, ws);
        return ToolOutcome::ok(result);
    }
    let Some(id) = optional_str(args, "workspace") else {
        return unknown();
    };
    let close = name == "runvil_close";
    let workspace = {
        let mut all = session
            .workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if close {
            all.remove(id)
        } else {
            all.get(id).cloned()
        }
    };
    let Some(ws) = workspace else {
        return unknown();
    };
    if close {
        return ToolOutcome::ok(json!({"closed":true}));
    }
    let mut result = json!(ws.info());
    result["workspace"] = json!(id);
    ToolOutcome::ok(result)
}
