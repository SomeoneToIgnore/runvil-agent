use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use runvil::{Error, ErrorCode, ErrorFact, PromptFinder};
use serde_json::Value;

use crate::diagnostics::{Diagnostic, EXIT_USAGE_OR_CHECK};

pub struct PromptDiscovery {
    pub finder: Arc<AgentPromptFinder>,
    pub entry_name: String,
    pub prompt_dir: PathBuf,
    pub prompt_display: String,
    pub searched_dirs: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
pub struct AgentPromptFinder {
    searched_dirs: Vec<PathBuf>,
    resolved_paths: Mutex<BTreeMap<String, PathBuf>>,
}

impl AgentPromptFinder {
    pub fn discover(
        prompt: &Path,
        cli_prompt_dirs: &[PathBuf],
    ) -> Result<PromptDiscovery, Diagnostic> {
        let env_dirs = env::var_os("RUNVIL_INCLUDE_DIRS")
            .map(|value| {
                env::split_paths(&value)
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Self::discover_with_env_dirs(prompt, cli_prompt_dirs, &env_dirs)
    }

    pub fn discover_with_env_dirs(
        prompt: &Path,
        cli_prompt_dirs: &[PathBuf],
        env_prompt_dirs: &[PathBuf],
    ) -> Result<PromptDiscovery, Diagnostic> {
        verify_prompt_file(prompt)?;

        let entry_name = prompt
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| {
                Diagnostic::new(
                    EXIT_USAGE_OR_CHECK,
                    "cli.invalid_path",
                    format!("prompt path has no UTF-8 file name: {prompt:?}"),
                    "Pass a local UTF-8 `.md` file path as `<PROMPT_FILE>`.",
                )
            })?
            .to_owned();

        let prompt_dir = prompt
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        let mut raw_dirs = Vec::new();
        raw_dirs.push((prompt_dir.clone(), "prompt directory"));
        for dir in cli_prompt_dirs {
            raw_dirs.push((dir.clone(), "--include-dir"));
        }
        for dir in env_prompt_dirs {
            raw_dirs.push((dir.clone(), "RUNVIL_INCLUDE_DIRS"));
        }

        let mut searched_dirs = Vec::new();
        let mut seen_canonical = BTreeSet::new();
        let mut resolved_paths = BTreeMap::new();
        resolved_paths.insert(entry_name.clone(), prompt.to_path_buf());
        let mut winners = BTreeMap::<String, PathBuf>::new();
        let mut warnings = Vec::new();

        for (dir, origin) in raw_dirs {
            let canonical = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if !seen_canonical.insert(canonical) {
                continue;
            }
            let listed = list_md_files(&dir).map_err(|error| {
                Diagnostic::new(
                    EXIT_USAGE_OR_CHECK,
                    "cli.include_dir_invalid",
                    format!("cannot read prompt directory {dir:?} (from {origin}): {error}"),
                    format!(
                        "Verify the directory {dir:?} exists and is readable, or update `{origin}`."
                    ),
                )
                .with_fact("path", Value::from(dir.to_string_lossy().into_owned()))
            })?;

            for name in listed {
                if let Some(winner_dir) = winners.get(&name) {
                    warnings.push(format!(
                        "duplicate prompt {name:?} found in {}; using {}",
                        dir.to_string_lossy(),
                        winner_dir.to_string_lossy(),
                    ));
                } else {
                    winners.insert(name.clone(), dir.clone());
                    resolved_paths
                        .entry(name.clone())
                        .or_insert_with(|| dir.join(&name));
                }
            }
            searched_dirs.push(dir);
        }

        let finder = Arc::new(Self {
            searched_dirs: searched_dirs.clone(),
            resolved_paths: Mutex::new(resolved_paths),
        });

        Ok(PromptDiscovery {
            finder,
            entry_name,
            prompt_dir,
            prompt_display: prompt.to_string_lossy().into_owned(),
            searched_dirs,
            warnings,
        })
    }

    pub fn prompt_paths(&self) -> BTreeMap<String, PathBuf> {
        self.resolved_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn resolve_path(&self, name: &str) -> Option<PathBuf> {
        if let Some(path) = self
            .resolved_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(name)
            .cloned()
        {
            return Some(path);
        }

        let rel = safe_relative_prompt_path(name)?;
        for dir in &self.searched_dirs {
            let candidate = dir.join(&rel);
            if fs::metadata(&candidate).is_ok_and(|metadata| metadata.is_file()) {
                self.resolved_paths
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(name.to_owned(), candidate.clone());
                return Some(candidate);
            }
        }
        None
    }
}

impl PromptFinder for AgentPromptFinder {
    fn find(&self, name: &str) -> Result<String, Error> {
        let Some(path) = self.resolve_path(name) else {
            return Err(missing_prompt_error(name));
        };
        read_prompt_file(name, &path)
    }
}

fn verify_prompt_file(path: &Path) -> Result<(), Diagnostic> {
    fs::read_to_string(path).map(|_| ()).map_err(|error| {
        let (code, fix) = match error.kind() {
            io::ErrorKind::NotFound => (
                "cli.file_not_found",
                format!("Verify the prompt file path {path:?} exists and retry."),
            ),
            io::ErrorKind::InvalidData => (
                "cli.invalid_utf8",
                format!("Save prompt file {path:?} as valid UTF-8 text."),
            ),
            _ => (
                "cli.io_error",
                format!("Verify read permissions on prompt file {path:?}."),
            ),
        };
        Diagnostic::new(
            EXIT_USAGE_OR_CHECK,
            code,
            format!("cannot read prompt file {path:?}: {error}"),
            fix,
        )
        .with_fact("path", Value::from(path.to_string_lossy().into_owned()))
    })
}

fn list_md_files(directory: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if Path::new(name).extension() != Some(OsStr::new("md")) {
            continue;
        }
        match fs::metadata(entry.path()) {
            Ok(metadata) if metadata.is_file() => names.push(name.to_owned()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn safe_relative_prompt_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || !name.contains('/') {
        return None;
    }
    let path = Path::new(name);
    if path.extension() != Some(OsStr::new("md")) {
        return None;
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => clean.push(segment),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

fn missing_prompt_error(name: &str) -> Error {
    let mut error = Error::new(
        ErrorCode::NotFound,
        format!("no prompt named {name}"),
        "No prompt has that name.",
    );
    error
        .facts
        .insert(ErrorFact::Name, Value::String(name.to_owned()));
    error
}

fn read_prompt_file(name: &str, path: &Path) -> Result<String, Error> {
    fs::read_to_string(path).map_err(|failure| {
        let code = match failure.kind() {
            io::ErrorKind::NotFound => ErrorCode::NotFound,
            io::ErrorKind::InvalidData => ErrorCode::NotUtf8,
            _ => ErrorCode::Io,
        };
        let mut error = Error::new(
            code,
            format!("prompt {name}: cannot read {path:?}: {failure}"),
            code.prose(),
        );
        error
            .facts
            .insert(ErrorFact::Name, Value::String(name.to_owned()));
        error.facts.insert(
            ErrorFact::Path,
            Value::String(path.to_string_lossy().into_owned()),
        );
        error
    })
}

#[cfg(test)]
mod tests {
    use std::process;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn maps_prompt_dir_cli_dirs_and_safe_nested_paths_in_priority_order() {
        let root = temp_dir("priority");
        let prompt_dir = root.join("entry");
        let nested_dir = prompt_dir.join("sub");
        let extra_dir = root.join("extra");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::create_dir_all(&extra_dir).unwrap();

        let main = prompt_dir.join("main.md");
        fs::write(&main, "main").unwrap();
        fs::write(prompt_dir.join("shared.md"), "from-prompt-dir").unwrap();
        fs::write(nested_dir.join("nested.md"), "from-nested").unwrap();
        fs::write(extra_dir.join("shared.md"), "from-extra-dir").unwrap();
        fs::write(extra_dir.join("only_extra.md"), "from-only-extra").unwrap();
        fs::write(root.join("outside.md"), "outside").unwrap();

        let discovery =
            AgentPromptFinder::discover_with_env_dirs(&main, std::slice::from_ref(&extra_dir), &[])
                .unwrap();

        assert_eq!(discovery.finder.find("main.md").unwrap(), "main");
        assert_eq!(
            discovery.finder.find("shared.md").unwrap(),
            "from-prompt-dir"
        );
        assert_eq!(
            discovery.finder.find("only_extra.md").unwrap(),
            "from-only-extra"
        );
        assert_eq!(
            discovery.finder.find("sub/nested.md").unwrap(),
            "from-nested"
        );
        assert_eq!(
            discovery
                .finder
                .find("../outside.md")
                .expect_err("parent traversal must be rejected")
                .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            discovery.warnings,
            vec![format!(
                "duplicate prompt \"shared.md\" found in {}; using {}",
                extra_dir.to_string_lossy(),
                prompt_dir.to_string_lossy(),
            )]
        );
        assert_eq!(
            discovery.finder.prompt_paths().get("sub/nested.md"),
            Some(&nested_dir.join("nested.md"))
        );

        fs::remove_dir_all(root).unwrap();
    }

    fn temp_dir(label: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "runvil-agent-prompts-{label}-{}-{id}",
            process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
