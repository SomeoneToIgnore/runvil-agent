//! Single-open SQLite journal lifecycle, replay parent lookup, and store dumps.

use std::io;
use std::path::{Path, PathBuf};

use runvil::harness::RunId;
use runvil::{ErrorCode, ErrorFact};
use runvil_client::{make_failure_error, with_fact};
use runvil_journal::{ForkPoint, Journal, JournalError, Launch, Session, StopCondition};

use crate::discovery::ensure_parent_dir;
use crate::runner::HostError;
use crate::runner::broker::non_empty_env;

const DEFAULT_JOURNAL_PATH: &str = ".runvil/journal.db";

/// Replay parent run and cutoff specification (`replay`, `step`, `continue`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaySpec {
    /// Recorded parent run identifier to fork from.
    pub parent_run_id: RunId,
    /// Replay cutoff point in the parent run.
    pub fork_point: ForkPoint,
}

/// Journal, breakpoint, store-dump, and replay configuration for a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JournalOptions {
    /// Explicit `--journal <PATH>` override.
    pub journal: Option<PathBuf>,
    /// Optional breakpoint or step stop condition.
    pub stop: Option<StopCondition>,
    /// Optional `--dump-store <DIR>` destination.
    pub dump_store: Option<PathBuf>,
    /// Optional replay parent specification.
    pub replay: Option<ReplaySpec>,
}

pub(super) struct ReplayPreflight {
    pub(super) journal: Journal,
    pub(super) prompt_from_parent: PathBuf,
    pub(super) model_from_parent: Option<String>,
    pub(super) fallback_args: String,
    pub(super) spec: ReplaySpec,
}

pub(super) struct OpenedSession {
    pub(super) journal: Journal,
    pub(super) session: Session,
    pub(super) warnings: Vec<String>,
}

/// Resolves the SQLite journal file path from an explicit `--journal` flag,
/// `RUNVIL_JOURNAL`, or `.runvil/journal.db`.
#[must_use]
pub fn resolve_journal_path(explicit: Option<&Path>) -> PathBuf {
    configured_journal_path(explicit).unwrap_or_else(|| PathBuf::from(DEFAULT_JOURNAL_PATH))
}

/// Prefer the caller's path over RUNVIL_JOURNAL. Leave defaults to the Host.
#[must_use]
pub fn configured_journal_path(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| non_empty_env("RUNVIL_JOURNAL").map(PathBuf::from))
}

/// Opens an existing journal once on `replay` / `step` / `continue` and reads
/// the parent run's launch metadata on that same SQLite connection.
pub(super) async fn load_replay_preflight(
    explicit_journal: Option<&Path>,
    spec: ReplaySpec,
) -> Result<ReplayPreflight, HostError> {
    let journal_path = resolve_journal_path(explicit_journal);
    let journal = match Journal::open_existing(&journal_path).await {
        Ok(Some(journal)) => journal,
        Ok(None) => return Err(HostError::JournalNotFound(journal_path)),
        Err(source) => {
            return Err(HostError::Journal {
                code: "journal.open_failed",
                source: Box::new(source),
            });
        }
    };
    let parent_info = journal
        .run_info(spec.parent_run_id)
        .await
        .map_err(|source| HostError::Journal {
            code: "journal.read_failed",
            source: Box::new(source),
        })?;
    Ok(ReplayPreflight {
        journal,
        prompt_from_parent: PathBuf::from(parent_info.launch.prompt),
        model_from_parent: parent_info.launch.model,
        fallback_args: parent_info.launch.args,
        spec,
    })
}

/// Starts a fresh journal session or forks from an already-opened replay
/// journal without re-opening SQLite.
pub(super) async fn start_or_fork_session(
    jpath: Option<&Path>,
    replay: Option<ReplayPreflight>,
    launch: Launch,
    stop: Option<StopCondition>,
) -> Result<Option<OpenedSession>, HostError> {
    if let Some(preflight) = replay {
        let session = preflight
            .journal
            .fork(
                preflight.spec.parent_run_id,
                preflight.spec.fork_point,
                Some(launch),
            )
            .await
            .map_err(|source| HostError::Journal {
                code: "journal.fork_failed",
                source: Box::new(source),
            })?;
        if let Some(condition) = stop {
            session.set_stop_condition(condition);
        }
        return Ok(Some(OpenedSession {
            journal: preflight.journal,
            session,
            warnings: Vec::new(),
        }));
    }

    let Some(path) = jpath else {
        return Ok(None);
    };
    let journal = open_journal_creating_dir(path).await?;
    let mut warnings = Vec::new();
    if let Some((stale_id, _)) =
        journal
            .unfinished()
            .await
            .map_err(|source| HostError::Journal {
                code: "journal.read_failed",
                source: Box::new(source),
            })?
    {
        match journal
            .abandon(
                stale_id,
                "abandoned unfinished run from a prior interrupted invocation",
            )
            .await
        {
            Ok(()) => warnings.push(format!(
                "abandoned unfinished run {} from a prior interrupted invocation",
                stale_id.get()
            )),
            Err(JournalError::RunEnded(_)) => {}
            Err(source) => {
                return Err(HostError::Journal {
                    code: "journal.abandon_failed",
                    source: Box::new(source),
                });
            }
        }
    }
    let session = journal.start(launch);
    if let Some(condition) = stop {
        session.set_stop_condition(condition);
    }
    Ok(Some(OpenedSession {
        journal,
        session,
        warnings,
    }))
}

async fn open_journal_creating_dir(path: &Path) -> Result<Journal, HostError> {
    if path.as_os_str() != ":memory:" {
        let owned = path.to_path_buf();
        let dir_res = tokio::task::spawn_blocking(move || ensure_parent_dir(&owned))
            .await
            .map_err(|join_err| HostError::Journal {
                code: "journal.io_error",
                source: Box::new(JournalError::Io {
                    context: String::from("join journal directory task"),
                    source: io::Error::other(join_err.to_string()),
                }),
            })?;
        if let Err((parent, error)) = dir_res {
            let err = make_failure_error(
                ErrorCode::Io,
                format!(
                    "cannot create journal directory {}: {error}",
                    parent.display()
                ),
            );
            let err = with_fact(err, ErrorFact::Path, parent.to_string_lossy().into_owned());
            let err = with_fact(err, ErrorFact::Reason, "journal_dir");
            return Err(HostError::Runtime {
                error: Box::new(err),
                notes: Vec::new(),
            });
        }
    }
    Journal::open(path)
        .await
        .map_err(|source| HostError::Journal {
            code: "journal.open_failed",
            source: Box::new(source),
        })
}

/// Materializes and exports store and VFS files on a blocking worker thread.
pub(super) async fn maybe_dump_store(
    journal: Option<&Journal>,
    run_id: RunId,
    cutoff: Option<usize>,
    dump_dir: Option<&Path>,
) -> Result<(Option<PathBuf>, usize), HostError> {
    let (Some(journal), Some(dir)) = (journal, dump_dir) else {
        return Ok((None, 0));
    };
    let files = journal
        .materialize(run_id, cutoff)
        .await
        .map_err(|source| HostError::Journal {
            code: "journal.materialize_failed",
            source: Box::new(source),
        })?;
    let target_dir = dir.to_path_buf();
    let export_dir = target_dir.clone();
    let exported = tokio::task::spawn_blocking(move || files.export(&export_dir))
        .await
        .map_err(|join_err| HostError::Journal {
            code: "journal.export_failed",
            source: Box::new(JournalError::Io {
                context: String::from("join store export task"),
                source: io::Error::other(join_err.to_string()),
            }),
        })?
        .map_err(|source| HostError::Journal {
            code: "journal.export_failed",
            source: Box::new(source),
        })?;
    Ok((Some(target_dir), exported.len()))
}

pub(super) fn default_journal_path() -> PathBuf {
    PathBuf::from(DEFAULT_JOURNAL_PATH)
}
