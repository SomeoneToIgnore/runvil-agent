use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::env::consts::DLL_EXTENSION;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::diagnostics::{Diagnostic, EXIT_PLUGIN};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PluginTier {
    PromptDir = 1,
    CliDir = 2,
    UserDir = 3,
    SystemDir = 4,
    ExplicitFile = 5,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPluginFile {
    pub path: PathBuf,
    pub tier: PluginTier,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPlugins {
    pub files: Vec<DiscoveredPluginFile>,
    pub searched_dirs: Vec<PathBuf>,
    pub warnings: Vec<String>,
    pub load_builtins: bool,
}

#[derive(Debug, Clone)]
pub struct PluginSearchConfig {
    pub prompt_dir: PathBuf,
    pub cli_dirs: Vec<PathBuf>,
    pub cli_files: Vec<PathBuf>,
    pub user_dir: Option<PathBuf>,
    pub system_dir: Option<PathBuf>,
    pub allow_user_dir: bool,
    pub allow_system_dir: bool,
    pub allow_builtins: bool,
}

pub struct PluginFinder {
    config: PluginSearchConfig,
}

impl PluginFinder {
    pub fn new(config: PluginSearchConfig) -> Self {
        Self { config }
    }

    pub fn discover(&self) -> Result<DiscoveredPlugins, Diagnostic> {
        if !self.config.cli_files.is_empty() {
            return self.discover_explicit_allowlist();
        }

        let mut candidates = Vec::new();
        candidates.push((self.config.prompt_dir.clone(), PluginTier::PromptDir, false));
        for dir in &self.config.cli_dirs {
            candidates.push((dir.clone(), PluginTier::CliDir, true));
        }
        if self.config.allow_user_dir
            && let Some(dir) = &self.config.user_dir
        {
            candidates.push((dir.clone(), PluginTier::UserDir, false));
        }
        if self.config.allow_system_dir
            && let Some(dir) = &self.config.system_dir
        {
            candidates.push((dir.clone(), PluginTier::SystemDir, false));
        }

        let mut seen_dirs = BTreeSet::new();
        let mut seen_file_names = BTreeMap::<OsString, PathBuf>::new();
        let mut searched_dirs = Vec::new();
        let mut files = Vec::new();
        let mut warnings = Vec::new();

        for (dir, tier, required) in candidates {
            let canonical = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if !seen_dirs.insert(canonical) {
                continue;
            }
            searched_dirs.push(dir.clone());

            let listed = match list_plugin_files(&dir) {
                Ok(listed) => listed,
                Err(error) if !required && error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(plugin_dir_error(&dir, tier, &error)),
            };

            for path in listed {
                let Some(file_name) = path.file_name().map(OsStr::to_os_string) else {
                    continue;
                };
                if let Some(winner) = seen_file_names.get(&file_name) {
                    warnings.push(format!(
                        "duplicate plugin {} found in {}; using {}",
                        file_name.to_string_lossy(),
                        dir.to_string_lossy(),
                        winner.to_string_lossy(),
                    ));
                    continue;
                }
                seen_file_names.insert(file_name, path.clone());
                files.push(DiscoveredPluginFile { path, tier });
            }
        }

        Ok(DiscoveredPlugins {
            files,
            searched_dirs,
            warnings,
            load_builtins: self.config.allow_builtins,
        })
    }

    fn discover_explicit_allowlist(&self) -> Result<DiscoveredPlugins, Diagnostic> {
        let mut files = Vec::new();
        let mut searched_dirs = Vec::new();
        let mut seen_dirs = BTreeSet::new();
        let mut seen_file_names = BTreeMap::<OsString, PathBuf>::new();
        let mut warnings = Vec::new();

        for path in &self.config.cli_files {
            if let Some(file_name) = path.file_name().map(OsStr::to_os_string) {
                seen_file_names
                    .entry(file_name)
                    .or_insert_with(|| path.clone());
            }
            files.push(DiscoveredPluginFile {
                path: path.clone(),
                tier: PluginTier::ExplicitFile,
            });
        }

        for dir in &self.config.cli_dirs {
            let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            if !seen_dirs.insert(canonical) {
                continue;
            }
            searched_dirs.push(dir.clone());
            let listed = list_plugin_files(dir)
                .map_err(|error| plugin_dir_error(dir, PluginTier::CliDir, &error))?;
            for path in listed {
                let Some(file_name) = path.file_name().map(OsStr::to_os_string) else {
                    continue;
                };
                if let Some(winner) = seen_file_names.get(&file_name) {
                    warnings.push(format!(
                        "duplicate plugin {} found in {}; using {}",
                        file_name.to_string_lossy(),
                        dir.to_string_lossy(),
                        winner.to_string_lossy(),
                    ));
                    continue;
                }
                seen_file_names.insert(file_name, path.clone());
                files.push(DiscoveredPluginFile {
                    path,
                    tier: PluginTier::CliDir,
                });
            }
        }

        Ok(DiscoveredPlugins {
            files,
            searched_dirs,
            warnings,
            load_builtins: false,
        })
    }
}

pub fn default_user_plugin_dir() -> Option<PathBuf> {
    env::home_dir().map(|home| home.join(".runvil").join("plugins"))
}

pub fn default_system_plugin_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        Some(PathBuf::from("/Library/Application Support/Runvil/plugins"))
    }
    #[cfg(target_os = "windows")]
    {
        let root = env::var_os("ProgramData")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        Some(root.join("Runvil").join("plugins"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Some(PathBuf::from("/usr/lib/runvil/plugins"))
    }
}

fn list_plugin_files(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension() != Some(OsStr::new(DLL_EXTENSION)) {
            continue;
        }
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => entries.push((entry.file_name(), path)),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => entries.push((entry.file_name(), path)),
        }
    }
    entries.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(entries
        .into_iter()
        .map(|(_, path)| path)
        .collect::<Vec<_>>())
}

fn plugin_dir_error(dir: &Path, tier: PluginTier, error: &io::Error) -> Diagnostic {
    let fix = match tier {
        PluginTier::CliDir => {
            String::from("Verify the `--plugins-dir <DIR>` path exists and is readable.")
        }
        PluginTier::UserDir => String::from(
            "Fix permissions on `~/.runvil/plugins` or pass `--no-user-plugins` to skip it.",
        ),
        PluginTier::SystemDir => String::from(
            "Fix permissions on the system Runvil plugins directory or pass `--no-system-plugins` to skip it.",
        ),
        PluginTier::PromptDir | PluginTier::ExplicitFile => {
            format!("Verify directory {dir:?} exists and is readable.")
        }
    };
    Diagnostic::new(
        EXIT_PLUGIN,
        "plugin.load_failed",
        format!("cannot read plugin directory {dir:?}: {error}"),
        fix,
    )
    .with_fact("reason", Value::from("directory"))
    .with_fact("path", Value::from(dir.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use std::process;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn searches_prompt_cli_user_system_in_priority_order_and_deduplicates_names() {
        let root = temp_dir("order");
        let prompt_dir = root.join("prompt");
        let cli_dir = root.join("cli");
        let user_dir = root.join("user");
        let system_dir = root.join("system");
        fs::create_dir_all(&prompt_dir).unwrap();
        fs::create_dir_all(&cli_dir).unwrap();
        fs::create_dir_all(&user_dir).unwrap();
        fs::create_dir_all(&system_dir).unwrap();

        let ext = DLL_EXTENSION;
        let p_shared = prompt_dir.join(format!("shared.{ext}"));
        let c_shared = cli_dir.join(format!("shared.{ext}"));
        let c_only = cli_dir.join(format!("cli_only.{ext}"));
        let u_only = user_dir.join(format!("user_only.{ext}"));
        let s_shared = system_dir.join(format!("user_only.{ext}"));
        let s_only = system_dir.join(format!("system_only.{ext}"));

        for file in [&p_shared, &c_shared, &c_only, &u_only, &s_shared, &s_only] {
            fs::write(file, b"stub").unwrap();
        }
        fs::write(prompt_dir.join("notes.txt"), b"ignore").unwrap();

        let finder = PluginFinder::new(PluginSearchConfig {
            prompt_dir: prompt_dir.clone(),
            cli_dirs: vec![cli_dir.clone()],
            cli_files: Vec::new(),
            user_dir: Some(user_dir.clone()),
            system_dir: Some(system_dir.clone()),
            allow_user_dir: true,
            allow_system_dir: true,
            allow_builtins: true,
        });

        let discovered = finder.discover().unwrap();
        assert_eq!(
            discovered.files,
            vec![
                DiscoveredPluginFile {
                    path: p_shared,
                    tier: PluginTier::PromptDir,
                },
                DiscoveredPluginFile {
                    path: c_only,
                    tier: PluginTier::CliDir,
                },
                DiscoveredPluginFile {
                    path: u_only,
                    tier: PluginTier::UserDir,
                },
                DiscoveredPluginFile {
                    path: s_only,
                    tier: PluginTier::SystemDir,
                },
            ]
        );
        assert_eq!(
            discovered.searched_dirs,
            vec![prompt_dir, cli_dir, user_dir, system_dir]
        );
        assert_eq!(discovered.warnings.len(), 2);
        assert!(discovered.load_builtins);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn honors_disable_flags_and_missing_optional_dirs() {
        let root = temp_dir("disable");
        let prompt_dir = root.join("prompt");
        let user_dir = root.join("user");
        let system_dir = root.join("system");
        fs::create_dir_all(&prompt_dir).unwrap();
        fs::create_dir_all(&user_dir).unwrap();
        fs::create_dir_all(&system_dir).unwrap();

        let ext = DLL_EXTENSION;
        fs::write(user_dir.join(format!("u.{ext}")), b"stub").unwrap();
        fs::write(system_dir.join(format!("s.{ext}")), b"stub").unwrap();

        let finder = PluginFinder::new(PluginSearchConfig {
            prompt_dir: prompt_dir.clone(),
            cli_dirs: Vec::new(),
            cli_files: Vec::new(),
            user_dir: Some(user_dir),
            system_dir: Some(system_dir),
            allow_user_dir: false,
            allow_system_dir: false,
            allow_builtins: false,
        });

        let discovered = finder.discover().unwrap();
        assert_eq!(discovered.files, Vec::new());
        assert_eq!(discovered.searched_dirs, vec![prompt_dir]);
        assert!(!discovered.load_builtins);

        let missing_cli = PluginFinder::new(PluginSearchConfig {
            prompt_dir: root.join("prompt"),
            cli_dirs: vec![root.join("missing")],
            cli_files: Vec::new(),
            user_dir: Some(root.join("absent-user")),
            system_dir: Some(root.join("absent-system")),
            allow_user_dir: true,
            allow_system_dir: true,
            allow_builtins: true,
        });
        let err = missing_cli.discover().unwrap_err();
        assert_eq!(err.exit_code(), EXIT_PLUGIN);
        assert_eq!(err.code(), "plugin.load_failed");

        fs::remove_dir_all(root).unwrap();
    }

    fn temp_dir(label: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "runvil-agent-plugins-{label}-{}-{id}",
            process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
