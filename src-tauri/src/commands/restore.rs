//! Standalone restore commands (v1.1 Epic 2): pick and inspect an archive, start a restore,
//! cancel it. The pipeline itself lives in `pgwhy_workflow::restore`; this layer resolves the
//! connection, re-inspects the archive (never trusting the webview's copy), gates the pg_restore
//! version, resolves the password, optionally takes a safety backup, and forwards live events.

use crate::commands::backup::{chrono_stamp, run_backup};
use crate::state::AppState;
use pgwhy_core::config::ConnectionId;
use pgwhy_core::{AppError, AppResult, ErrorKind};
use pgwhy_pgtools::{
    ArchiveCheck, ArchiveHeader, ArchiveInspection, DiscoveredTool, FailureCause, PgVersion,
    ToolKind, ToolRegistry,
};
use pgwhy_workflow::restore::{RestoreEvent, RestoreSettings};
use pgwhy_workflow::{check_target, require_typed_name, RestoreMode, RestoreRequest, RunId};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::ipc::Channel;
use tauri::State;

/// What the restore dialog shows before the user commits to anything.
#[derive(Debug, Clone, Serialize)]
pub struct RestoreInspectionView {
    pub archive: ArchiveInspection,
    pub tool: String,
    /// The source database recorded in the archive header, when readable.
    pub dbname: Option<String>,
    pub dumped_from: Option<String>,
    pub dumped_by: Option<String>,
    pub toc_entries: Option<u32>,
    /// Refusals that must disable the Start button (plain SQL, unreadable, version gate, …).
    pub blockers: Vec<String>,
}

fn plain_sql(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 64];
    let Ok(n) = f.read(&mut head) else {
        return false;
    };
    let text = String::from_utf8_lossy(&head[..n]);
    !text.starts_with("PGDMP") && text.contains("PostgreSQL database dump")
}

/// The tools to read an archive with. A too-old refusal tells the user to install newer tools and
/// that pgWhy will find them, so look again before refusing rather than trusting the cached list.
async fn registry_for_archive(
    state: &AppState,
    header: Option<&ArchiveHeader>,
) -> Arc<ToolRegistry> {
    let registry = state.tool_registry(false).await;
    match header.and_then(|h| h.dumped_by.as_ref()) {
        Some(v) if registry.select(ToolKind::PgRestore, v.major).is_none() => {
            state.tool_registry(true).await
        }
        _ => registry,
    }
}

/// The pg_restore for an archive, plus what stops it being restored. When the version gate refuses,
/// its message replaces pg_restore's own "unsupported version": same problem, but it says what to
/// install.
fn gate_archive(
    registry: &ToolRegistry,
    dumped_by: Option<&PgVersion>,
    inspection: &ArchiveInspection,
) -> (Option<DiscoveredTool>, Vec<String>) {
    let mut blockers = Vec::new();
    let gate = dumped_by.map(|v| pgwhy_pgtools::require_pg_restore(registry, v));
    let superseded =
        matches!(gate, Some(Err(_))) && inspection.cause == Some(FailureCause::VersionMismatch);
    if !(inspection.reusable || superseded) {
        blockers.push(
            inspection
                .reason
                .clone()
                .unwrap_or_else(|| "pg_restore could not read this archive".into()),
        );
    }
    let tool = match gate {
        Some(Ok(tool)) => Some(tool),
        Some(Err(e)) => {
            blockers.push(match e.hint {
                Some(hint) => format!("{}. {hint}", e.message),
                None => e.message,
            });
            registry.highest(ToolKind::PgRestore).cloned()
        }
        None => registry.highest(ToolKind::PgRestore).cloned(),
    };
    (tool, blockers)
}

/// Native file picker for a restore source. Deliberately unfiltered: pg_dump and pgAdmin don't add
/// an extension, so a good archive can be called anything, and macOS would grey out every name a
/// filter doesn't list. The file's contents decide, in [`restore_inspect`].
#[tauri::command]
pub async fn pick_restore_archive<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> AppResult<Option<PathBuf>> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_file(move |p| {
        let _ = tx.send(p.and_then(|p| p.into_path().ok()));
    });
    let path = rx.await.ok().flatten();
    if let Some(p) = &path {
        state.grants.grant_read_file(p);
    }
    Ok(path)
}

/// Read an archive's header before starting: versions (for the gate), source database, TOC size,
/// and any reason the archive cannot be restored.
#[tauri::command]
pub async fn restore_inspect(
    state: State<'_, AppState>,
    path: PathBuf,
) -> AppResult<RestoreInspectionView> {
    // Archives come from the restore picker or from the backup folder (history rows).
    let path = state.check_path(&path, false)?;
    let mut blockers = Vec::new();
    if path.is_dir() {
        blockers.push(
            "this is a directory-format archive; choose the single-file (.dump) archive instead"
                .to_string(),
        );
    }
    let file_header = pgwhy_pgtools::read_archive_header(&path);
    let registry = registry_for_archive(&state, file_header.as_ref()).await;
    let inspect_tool = registry
        .highest(ToolKind::PgRestore)
        .cloned()
        .ok_or_else(|| {
            AppError::new(
                ErrorKind::ToolMissing,
                "no pg_restore was found on this machine, so archives cannot be read",
            )
            .with_hint("install PostgreSQL client tools, or set their folder in Settings")
        })?;
    let ctx = state.run_context()?;
    let inspection =
        pgwhy_pgtools::inspect_archive(&inspect_tool, &path, ArchiveCheck::TocOnly, &ctx).await?;

    if plain_sql(&path) {
        blockers.push(
            "this is a plain-SQL dump (pg_dump -Fp), which restores through psql. pgWhy restores \
             custom-format archives; take the backup in custom format instead"
                .to_string(),
        );
    }
    // A pg_restore too old to list the archive leaves no TOC header; ours still names the versions.
    let header = inspection.toc.as_ref().map(|t| &t.header);
    let dumped_by = header
        .and_then(|h| h.dumped_by.clone())
        .or_else(|| file_header.as_ref().and_then(|h| h.dumped_by.clone()));
    // The gate: pg_restore must be at least the pg_dump that wrote the archive.
    let (tool, gate_blockers) = gate_archive(&registry, dumped_by.as_ref(), &inspection);
    blockers.extend(gate_blockers);
    let tool = tool.ok_or_else(|| {
        AppError::new(
            ErrorKind::ToolMissing,
            "no pg_restore was found on this machine",
        )
    })?;

    Ok(RestoreInspectionView {
        archive: inspection.clone(),
        tool: format!("{} {}", tool.path.display(), tool.version),
        dbname: header
            .and_then(|h| h.dbname.clone())
            .or_else(|| file_header.as_ref().and_then(|h| h.dbname.clone())),
        dumped_from: header
            .and_then(|h| h.dumped_from.as_ref())
            .or_else(|| file_header.as_ref().and_then(|h| h.dumped_from.as_ref()))
            .map(|v| v.raw.clone()),
        dumped_by: dumped_by.map(|v| v.raw),
        toc_entries: header.and_then(|h| h.toc_entries),
        blockers,
    })
}

/// Everything the dialog collected.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RestoreStartRequest {
    pub path: PathBuf,
    /// The new database name, or the existing one being restored over.
    pub database: String,
    pub mode: RestoreMode,
    /// Copy encoding/locale from this database when creating a new one.
    #[serde(default)]
    pub locale_from: Option<String>,
    #[serde(default)]
    pub settings: RestoreSettings,
    /// Required for `on_top`.
    #[serde(default)]
    pub typed_name: Option<String>,
    /// Take a custom-format backup before an in-place restore.
    #[serde(default)]
    pub backup_first: bool,
    /// The id that safety backup runs under, chosen by the dialog so it can cancel it
    /// (`backup_cancel`): the restore's own id does not exist until the backup is done.
    #[serde(default)]
    pub backup_id: Option<String>,
}

/// The destructive-operation gate for a restore, with the same context the engine builds.
fn check_restore(
    entry: &pgwhy_core::config::ConnectionEntry,
    request: &RestoreStartRequest,
) -> AppResult<()> {
    let db = &request.database;
    let action = match request.mode {
        RestoreMode::NewDatabase => format!("restore into {db}"),
        RestoreMode::Replace => format!("replace of {db}"),
        RestoreMode::OnTop => format!("restore over {db}"),
    };
    let ctx = crate::commands::databases::target(entry, db).context(&action);
    check_target(&ctx)?;
    if request.mode != RestoreMode::NewDatabase {
        require_typed_name(&ctx, request.typed_name.as_deref().unwrap_or(""))?;
    }
    Ok(())
}

/// Start a restore. Events stream over `events`; the finished (or failed) record is the result.
#[tauri::command]
pub async fn restore_start(
    state: State<'_, AppState>,
    connection_id: ConnectionId,
    request: RestoreStartRequest,
    events: Channel<RestoreEvent>,
) -> AppResult<pgwhy_workflow::OperationRecord> {
    let entry = state.manager.entry(&connection_id)?;
    // Refuse (tag, typed name) before any side effect: the safety backup below writes a dump of
    // the target to disk, which a refused restore must never do. Re-checked inside the engine.
    check_restore(&entry, &request)?;
    let request_path = state.check_path(&request.path, false)?;
    let file_header = pgwhy_pgtools::read_archive_header(&request_path);
    let registry = registry_for_archive(&state, file_header.as_ref()).await;
    // Before the inspection, whose failure could only say the archive can't be read.
    if let Some(v) = file_header.as_ref().and_then(|h| h.dumped_by.as_ref()) {
        pgwhy_pgtools::require_pg_restore(&registry, v)?;
    }
    let inspect_tool = registry
        .highest(ToolKind::PgRestore)
        .cloned()
        .ok_or_else(|| AppError::new(ErrorKind::ToolMissing, "no pg_restore was found"))?;
    let ctx = state.run_context()?;
    // Re-inspect server-side: the webview's copy is display only, and the gate must not be
    // bypassable by a stale or edited dialog.
    let inspection =
        pgwhy_pgtools::inspect_archive(&inspect_tool, &request_path, ArchiveCheck::TocOnly, &ctx)
            .await?;
    if plain_sql(&request_path) {
        return Err(AppError::new(
            ErrorKind::Refused,
            "plain-SQL dumps cannot be restored by pgWhy (they need psql)",
        )
        .with_hint("restore a custom-format archive, or run the .sql file with psql"));
    }
    if !inspection.reusable {
        return Err(AppError::new(
            ErrorKind::ToolFailed,
            inspection
                .reason
                .clone()
                .unwrap_or_else(|| "the archive cannot be read".into()),
        )
        .with_hint("take a new backup of the source database"));
    }
    let dumped_by = inspection
        .toc
        .as_ref()
        .and_then(|t| t.header.dumped_by.clone())
        .ok_or_else(|| {
            AppError::new(
                ErrorKind::ToolVersion,
                "the archive does not record which pg_dump wrote it, so the pg_restore version cannot be checked",
            )
        })?;
    let tool: DiscoveredTool = pgwhy_pgtools::require_pg_restore(&registry, &dumped_by)?;

    let locale = match request.mode {
        RestoreMode::NewDatabase => {
            match request.locale_from.as_deref().filter(|s| !s.is_empty()) {
                Some(source) => {
                    Some(crate::commands::databases::read_locale(&state, &entry, source).await?)
                }
                None => None,
            }
        }
        // A replaced database keeps its locale and encoding: the staging copy has to match the
        // database it will become.
        RestoreMode::Replace => {
            Some(crate::commands::databases::read_locale(&state, &entry, &request.database).await?)
        }
        RestoreMode::OnTop => None,
    };

    // The child's password: resolved here (keychain), never on argv.
    let (_endpoint, password, _lease) = state.tool_endpoint(&entry, &request.database).await?;

    let mut backup = None;
    if request.mode != RestoreMode::NewDatabase && request.backup_first {
        let id = request
            .backup_id
            .clone()
            .unwrap_or_else(|| format!("prerestore-{}-{}", request.database, chrono_stamp()));
        let done = run_backup(
            &state,
            &id,
            &connection_id,
            &request.database,
            &crate::commands::backup::BackupRequest::default(),
            None,
        )
        .await?;
        backup = Some(done.path);
    }

    let ch = events.clone();
    let sink: pgwhy_workflow::RestoreSink = Arc::new(move |e| {
        let _ = ch.send(e);
    });
    let rec = state
        .engine()
        .restore(RestoreRequest {
            connection: entry.clone(),
            database: request.database.clone(),
            archive: request_path,
            inspection,
            mode: request.mode,
            locale,
            settings: request.settings,
            typed_name: request.typed_name,
            backup,
            tool,
            password,
            on_event: Some(sink),
        })
        .await?;
    state.introspector.invalidate_server(&connection_id);
    Ok(rec)
}

/// Cancel a running restore by its record id (from the `started` event).
#[tauri::command]
pub fn restore_cancel(state: State<'_, AppState>, run_id: RunId) -> AppResult<bool> {
    state.engine().cancel_operation(&run_id)
}

/// The connection's own capabilities + database list, for the dialog's target pickers.
#[tauri::command]
pub async fn restore_targets(
    state: State<'_, AppState>,
    connection_id: ConnectionId,
) -> AppResult<RestoreTargets> {
    let dbs = state.introspector.databases(&connection_id).await?;
    let caps =
        crate::commands::databases::db_capabilities(state.clone(), connection_id.clone()).await;
    Ok(RestoreTargets {
        databases: dbs
            .iter()
            .filter(|d| !d.is_template)
            .map(|d| d.name.clone())
            .collect(),
        can_create_database: caps
            .as_ref()
            .map(|c| c.can_create_database)
            .unwrap_or(false),
        capabilities_error: caps.err().map(|e| e.message),
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreTargets {
    pub databases: Vec<String>,
    pub can_create_database: bool,
    pub capabilities_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgwhy_pgtools::discover::DiscoverySource;

    fn registry(major: u32) -> ToolRegistry {
        ToolRegistry {
            tools: vec![DiscoveredTool {
                kind: ToolKind::PgRestore,
                path: PathBuf::from(format!("/opt/pg{major}/bin/pg_restore")),
                version: PgVersion::parse(&format!("{major}.15")).unwrap(),
                source: DiscoverySource::Standard,
            }],
            searched: Vec::new(),
        }
    }

    fn unreadable(cause: FailureCause, reason: &str) -> ArchiveInspection {
        ArchiveInspection {
            path: PathBuf::from("/tmp/appdb"),
            size_bytes: Some(1),
            reusable: false,
            reason: Some(reason.into()),
            cause: Some(cause),
            toc: None,
        }
    }

    #[test]
    fn too_new_archive_says_what_to_install_instead_of_unsupported_version() {
        let inspection = unreadable(
            FailureCause::VersionMismatch,
            "pg_restore is too old: unsupported version (1.16) in file header",
        );
        let v18 = PgVersion::parse("18.6").unwrap();
        let (_, blockers) = gate_archive(&registry(16), Some(&v18), &inspection);
        assert_eq!(blockers.len(), 1, "{blockers:?}");
        assert!(
            blockers[0].starts_with("pg_restore 16 cannot restore a backup made by pg_dump 18."),
            "{}",
            blockers[0]
        );
        assert!(
            blockers[0].contains("PostgreSQL 18 client tools"),
            "{}",
            blockers[0]
        );
    }

    #[test]
    fn a_damaged_archive_is_still_reported_when_the_version_is_fine() {
        let inspection = unreadable(FailureCause::ArchiveCorrupt, "truncated");
        let v16 = PgVersion::parse("16.15").unwrap();
        let (tool, blockers) = gate_archive(&registry(16), Some(&v16), &inspection);
        assert_eq!(blockers, ["truncated"]);
        assert_eq!(tool.unwrap().version.major, 16);
    }

    #[test]
    fn an_archive_with_no_readable_header_keeps_the_tools_own_reason() {
        let inspection = unreadable(FailureCause::VersionMismatch, "unsupported version (1.99)");
        let (_, blockers) = gate_archive(&registry(16), None, &inspection);
        assert_eq!(blockers, ["unsupported version (1.99)"]);
    }
}
