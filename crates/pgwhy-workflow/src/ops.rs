//! The seam between the state machine and the outside world.
//!
//! The engine ([`crate::engine`]) owns ordering, persistence, markers, `renames_completed`,
//! cancel rules and recovery; everything that touches a server or spawns a tool goes through
//! [`RefreshOps`] / [`MaintenanceOps`]. [`crate::real::RealOps`] implements them over the
//! connection manager and pgwhy-pgtools; tests substitute a scripted fake to drive every
//! transition with injected failures.

use crate::definition::RefreshWorkflow;
use crate::history::{BackupRecord, CredentialsRecord, RunId, ScriptRecord, SessionInfo, StepId};
use crate::staging::{self, LocaleSpec};
use pgwhy_core::config::{ConnectionEntry, ConnectionId};
use pgwhy_core::conn::BoxFuture;
use pgwhy_core::{AppError, AppResult, ErrorKind};
use pgwhy_pgtools::{DiscoveredTool, FailureCause, ToolPassword};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::watch;

/// The pg tools selected (and version-gated) at preflight.
#[derive(Debug, Clone)]
pub struct PlannedTools {
    pub pg_dump: DiscoveredTool,
    pub pg_restore: DiscoveredTool,
}

/// What a retry run inherits from the run it retries.
#[derive(Debug, Clone)]
pub struct Resume {
    pub retry_of: RunId,
    /// The step the user asked to retry.
    pub from: StepId,
    /// Where this run begins (see the retry matrix in [`crate::retry`]).
    pub begins_at: StepId,
    /// The validated backup to reuse when `begins_at` is after the dump.
    pub backup: Option<BackupRecord>,
    /// Resume against the existing work database (`plan.staging_db`, or the target name for
    /// drop-first) instead of creating one. It is re-stamped with this run's marker.
    pub adopt_work_db: bool,
    /// State of the adopted work database (from the retried run's record).
    pub work_db_state: crate::history::WorkDbState,
    /// Marker-verified leftovers of the retried run to drop before creating a new database.
    pub drop_before_create: Vec<String>,
}

/// One compiled, ready-to-execute v2 step held in memory only for the duration of a run.
#[derive(Debug, Clone)]
pub enum CompiledExec {
    Sql {
        sql: String,
        preview_sql: String,
    },
    Verify {
        assertion: crate::pipeline::VerifyAssertion,
        sql: String,
        preview_sql: String,
    },
}

#[derive(Debug, Clone)]
pub struct CompiledPipelineStep {
    pub step_id: String,
    pub step_name: String,
    pub no_transaction: bool,
    pub exec: CompiledExec,
}

/// Everything a run needs, resolved by preflight before the confirmation: entries
/// and tags snapshotted at run start, tools, names, locale, the script snapshot and
/// credentials — held in memory only for the run.
#[derive(Debug, Clone)]
pub struct RunPlan {
    pub run_id: RunId,
    pub workflow: RefreshWorkflow,
    pub source: ConnectionEntry,
    pub target: ConnectionEntry,
    pub staging_db: String,
    pub old_db: String,
    /// The target did not exist at preflight.
    pub create_mode: bool,
    pub tools: Option<PlannedTools>,
    /// Standalone `pg_dump` (used by `in_place_target` with `pre_run_backup: true`).
    pub pg_dump_tool: Option<DiscoveredTool>,
    /// Standalone `pg_restore` (used by `from_backup_file` Custom/Directory).
    pub pg_restore_tool: Option<DiscoveredTool>,
    /// Discovered `psql` (used by `from_backup_file` Plain `.sql`).
    pub psql_tool: Option<DiscoveredTool>,
    /// Pre-existing archive for `from_backup_file` workflows.
    pub external_archive: Option<(BackupRecord, pgwhy_pgtools::ArchiveKind)>,
    pub locale: Option<LocaleSpec>,
    pub script: Option<ScriptRecord>,
    /// Compiled v2 transform + verify steps (held in memory only; may hold substituted secrets).
    pub pipeline: Vec<CompiledPipelineStep>,
    /// Secret parameter values substituted into `pipeline` (memory only, Debug-masked). Every
    /// error or output line a pipeline step produces is passed through [`redact_secrets`] with
    /// these before it is recorded or emitted.
    pub secret_values: Vec<pgwhy_core::secret::Secret>,
    /// Hash of every enabled step's Template-mode compiled SQL (linked scripts inlined),
    /// recorded by preflight. `Engine::start` recompiles and refuses if it changed.
    pub pipeline_pin: Option<String>,
    /// Hash of just the transform steps (see [`crate::retry::pipeline_pins`]).
    pub transforms_hash: Option<String>,
    /// Pause after Verify so the user can inspect staging before swapping or dropping.
    pub pause_before_swap: bool,
    /// In-place dry run: execute transforms + verify in one transaction and unconditionally ROLLBACK.
    pub dry_run: bool,
    /// Take a pre-run safety backup of target before mutating (`in_place_target`).
    pub pre_run_backup: bool,
    pub source_password: Option<ToolPassword>,
    pub target_password: Option<ToolPassword>,
    pub credentials: CredentialsRecord,
    pub source_version: Option<String>,
    pub target_version: Option<String>,
    /// Catalog pre-count of tables to dump ("~Y").
    pub estimated_objects: Option<u64>,
    /// Folder this workflow's backups live in (retention applies per folder).
    pub backup_dir: PathBuf,
    pub resume: Option<Resume>,
    pub warnings: Vec<String>,
    pub fingerprint: String,
    pub remembered: bool,
}

/// What replaces a secret value in recorded text.
pub const REDACTED: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

/// Replace every occurrence of each secret in `text` (as typed, and as it appears in a SQL
/// literal, with quotes or backslashes doubled) with [`REDACTED`].
///
/// Rule for short secrets: a value of four or more characters is masked wherever it occurs; a
/// shorter one would mangle ordinary words ("a", "12"), so it is masked only where it stands
/// alone, with no letter, digit or underscore on either side. Empty values are ignored.
pub fn redact_secrets(text: &str, secrets: &[pgwhy_core::secret::Secret]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        let raw = s.expose();
        if raw.is_empty() {
            continue;
        }
        let mut forms = vec![raw.to_string()];
        let doubled_quote = raw.replace('\'', "''");
        let doubled_backslash = raw.replace('\\', "\\\\");
        let both = doubled_backslash.replace('\'', "''");
        for f in [doubled_quote, doubled_backslash, both] {
            if !forms.contains(&f) {
                forms.push(f);
            }
        }
        // Longest first so a form containing another is masked whole.
        forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
        for f in forms {
            out = if raw.chars().count() >= 4 {
                out.replace(&f, REDACTED)
            } else {
                replace_standalone(&out, &f)
            };
        }
    }
    out
}

fn replace_standalone(text: &str, needle: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (i, _) in text.match_indices(needle) {
        let before = text[..i].chars().next_back();
        let after = text[i + needle.len()..].chars().next();
        if i >= last && !before.is_some_and(word) && !after.is_some_and(word) {
            out.push_str(&text[last..i]);
            out.push_str(REDACTED);
            last = i + needle.len();
        }
    }
    out.push_str(&text[last..]);
    out
}

/// [`redact_secrets`] over every text field of an error, including its structured data.
pub fn redact_error(mut e: AppError, secrets: &[pgwhy_core::secret::Secret]) -> AppError {
    if secrets.is_empty() {
        return e;
    }
    e.message = redact_secrets(&e.message, secrets);
    e.hint = e.hint.map(|h| redact_secrets(&h, secrets));
    e.detail = e.detail.map(|d| redact_secrets(&d, secrets));
    if let Some(mut data) = e.data.take() {
        redact_json(&mut data, secrets);
        e.data = Some(data);
    }
    e
}

fn redact_json(v: &mut serde_json::Value, secrets: &[pgwhy_core::secret::Secret]) {
    match v {
        serde_json::Value::String(s) => *s = redact_secrets(s, secrets),
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| redact_json(x, secrets)),
        serde_json::Value::Object(o) => o.values_mut().for_each(|x| redact_json(x, secrets)),
        _ => {}
    }
}

impl RunPlan {
    /// A plan with names derived from the workflow and `now`; everything else empty. Preflight
    /// fills in the rest; tests use it directly.
    pub fn new(
        workflow: RefreshWorkflow,
        source: ConnectionEntry,
        target: ConnectionEntry,
        backup_dir: PathBuf,
        now: SystemTime,
    ) -> Self {
        let target_db = workflow.target.database.clone();
        let fingerprint = workflow.confirmation_fingerprint(None);
        let pause_before_swap = workflow.options.pause_before_swap;
        let pre_run_backup = match workflow.effective_source() {
            crate::pipeline::WorkflowSource::InPlaceTarget { pre_run_backup } => pre_run_backup,
            _ => false,
        };
        Self {
            run_id: RunId::new(),
            staging_db: staging::staging_name(&target_db, &staging::compact_timestamp(now)),
            old_db: staging::old_name(&target_db),
            workflow,
            source,
            target,
            create_mode: false,
            tools: None,
            pg_dump_tool: None,
            pg_restore_tool: None,
            psql_tool: None,
            external_archive: None,
            locale: None,
            script: None,
            pipeline: Vec::new(),
            secret_values: Vec::new(),
            pipeline_pin: None,
            transforms_hash: None,
            pause_before_swap,
            dry_run: false,
            pre_run_backup,
            source_password: None,
            target_password: None,
            credentials: CredentialsRecord {
                source: pgwhy_core::secret::CredentialSource::None,
                target: pgwhy_core::secret::CredentialSource::None,
            },
            source_version: None,
            target_version: None,
            estimated_objects: None,
            backup_dir,
            resume: None,
            warnings: Vec::new(),
            fingerprint,
            remembered: false,
        }
    }

    pub fn target_db(&self) -> &str {
        &self.workflow.target.database
    }

    pub fn source_db(&self) -> &str {
        match self.workflow.effective_source() {
            crate::pipeline::WorkflowSource::FromRemoteDb { source } => {
                if !source.database.is_empty() {
                    return &self.workflow.source.database;
                }
                &self.workflow.source.database
            }
            _ => &self.workflow.source.database,
        }
    }

    pub fn resolved_pg_dump(&self) -> Option<&DiscoveredTool> {
        self.pg_dump_tool
            .as_ref()
            .or_else(|| self.tools.as_ref().map(|t| &t.pg_dump))
    }

    pub fn resolved_pg_restore(&self) -> Option<&DiscoveredTool> {
        self.pg_restore_tool
            .as_ref()
            .or_else(|| self.tools.as_ref().map(|t| &t.pg_restore))
    }

    /// The database transforms / restores target.
    pub fn work_db(&self) -> &str {
        if self.workflow.is_in_place() {
            return self.target_db();
        }
        match self.workflow.options.strategy {
            crate::definition::ReplaceStrategy::StagingSwap => &self.staging_db,
            crate::definition::ReplaceStrategy::DropFirst => self.target_db(),
        }
    }

    /// The steps of this run, in order (before resume is applied).
    pub fn steps(&self) -> Vec<StepId> {
        use crate::definition::ReplaceStrategy::*;
        use crate::pipeline::WorkflowSource;

        match self.workflow.effective_source() {
            WorkflowSource::InPlaceTarget { .. } => {
                let mut s = Vec::new();
                if self.pre_run_backup && !self.dry_run {
                    s.push(StepId::Dump);
                }
                s.push(StepId::PostRestore);
                s.push(StepId::Verify);
                s
            }
            WorkflowSource::FromBackupFile { .. } => {
                let mut s = Vec::new();
                if self.workflow.options.strategy == DropFirst {
                    s.push(StepId::DropTarget);
                }
                s.extend([
                    StepId::CreateDatabase,
                    StepId::Restore,
                    StepId::PostRestore,
                    StepId::Verify,
                ]);
                if self.workflow.options.strategy == StagingSwap {
                    s.push(StepId::Swap);
                }
                s
            }
            WorkflowSource::FromRemoteDb { .. } => {
                let mut s = vec![StepId::Dump];
                if self.workflow.options.strategy == DropFirst {
                    s.push(StepId::DropTarget);
                }
                s.extend([
                    StepId::CreateDatabase,
                    StepId::Restore,
                    StepId::PostRestore,
                    StepId::Verify,
                ]);
                if self.workflow.options.strategy == StagingSwap {
                    s.push(StepId::Swap);
                }
                s
            }
        }
    }
}

/// Live progress of one step (step / object ~x of ~y / bytes / elapsed — no percentage).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepProgress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_object: Option<String>,
    pub objects_done: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objects_total: Option<u64>,
    /// Render the total as "~Y" (dump pre-count).
    pub total_is_estimate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_written: Option<u64>,
    pub elapsed_ms: u64,
}

/// What an op reports while it runs.
#[derive(Debug, Clone)]
pub enum OpEvent {
    Progress(StepProgress),
    /// One line of tool output / script message.
    Output(String),
}

/// Cancellation for one run: a flag the engine and SQL steps watch, plus the pgtools handle
/// that kills the active child's process group.
#[derive(Debug, Clone)]
pub struct RunCancel {
    tx: Arc<watch::Sender<bool>>,
    tools: pgwhy_pgtools::CancelHandle,
}

impl Default for RunCancel {
    fn default() -> Self {
        Self::new()
    }
}

impl RunCancel {
    pub fn new() -> Self {
        Self {
            tx: Arc::new(watch::channel(false).0),
            tools: pgwhy_pgtools::CancelHandle::new(),
        }
    }

    pub fn cancel(&self) {
        self.tx.send_replace(true);
        self.tools.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolves once cancelled.
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }

    pub fn tools(&self) -> &pgwhy_pgtools::CancelHandle {
        &self.tools
    }
}

/// Per-op context: cancellation and the event emitter.
#[derive(Clone)]
pub struct OpCtx {
    pub cancel: RunCancel,
    emit: Arc<dyn Fn(OpEvent) + Send + Sync>,
}

impl OpCtx {
    pub fn new(cancel: RunCancel, emit: Arc<dyn Fn(OpEvent) + Send + Sync>) -> Self {
        Self { cancel, emit }
    }

    pub fn emit(&self, ev: OpEvent) {
        (self.emit)(ev)
    }

    pub fn output(&self, line: impl Into<String>) {
        self.emit(OpEvent::Output(line.into()))
    }
}

/// Outcome of a child-process step.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolStepDone {
    pub exit_code: Option<i32>,
    pub output_tail: Vec<String>,
    pub log_path: Option<PathBuf>,
    pub objects_done: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DumpDone {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub dumped_by: String,
    pub tool: ToolStepDone,
}

/// Reusability verdict of a backup file (retry matrix: reuse requires it, not just a parse).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupVerdict {
    pub reusable: bool,
    pub reason: Option<String>,
    pub cause: Option<FailureCause>,
    pub toc_items: Option<u64>,
    pub dumped_by: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScriptDone {
    pub statements: usize,
    pub output_tail: Vec<String>,
}

/// A database on the target server as the maintenance connection sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbFact {
    pub name: String,
    pub comment: Option<String>,
    pub owner: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedXact {
    pub gid: String,
    pub database: String,
    pub owner: String,
    pub prepared_at: String,
}

/// Opaque guard returned by [`RefreshOps::quiesce`]; dropping it releases the quiesce.
pub type QuiesceToken = Box<dyn std::any::Any + Send>;

/// Server/tool operations of a run (real or fake).
pub trait RefreshOps: Send + Sync {
    /// `pg_dump` the source to `out` (custom format), full output appended to `log`.
    fn dump<'a>(
        &'a self,
        plan: &'a RunPlan,
        out: &'a Path,
        log: &'a Path,
        ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<DumpDone>>;
    /// Reusability verdict for a backup file (`pg_restore -l`).
    fn inspect_backup<'a>(
        &'a self,
        plan: &'a RunPlan,
        path: &'a Path,
        ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<BackupVerdict>>;
    /// `pg_restore` `archive` into `into_db` on the target server. Errors carry pgtools'
    /// `data` (`cause`, `failed_items`, `stderr_tail`, `exit_code`, `log_path`).
    #[allow(clippy::too_many_arguments)]
    fn restore<'a>(
        &'a self,
        plan: &'a RunPlan,
        archive: &'a Path,
        into_db: &'a str,
        total_items: Option<u64>,
        log: &'a Path,
        ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<ToolStepDone>>;
    /// Run the post-restore script against `db` in the script's mode.
    fn run_script<'a>(
        &'a self,
        plan: &'a RunPlan,
        db: &'a str,
        script: &'a ScriptRecord,
        ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<ScriptDone>>;
    /// `pg_restore` `archive` into `into_db` on `target`, with a caller-chosen tool. This is the
    /// standalone-restore path: no workflow, no source, no plan.
    #[allow(clippy::too_many_arguments)]
    fn restore_archive<'a>(
        &'a self,
        target: &'a ConnectionEntry,
        tool: &'a pgwhy_pgtools::DiscoveredTool,
        password: Option<&'a ToolPassword>,
        archive: &'a Path,
        into_db: &'a str,
        opts: &'a pgwhy_pgtools::RestoreOptions,
        log: &'a Path,
        ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<ToolStepDone>>;

    /// Connect to `target`/`db` and run the sanity check (`None` = the default "has user
    /// tables"), closing the connection before returning.
    fn verify_database<'a>(
        &'a self,
        target: &'a ConnectionEntry,
        db: &'a str,
        sanity_query: Option<&'a str>,
        ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<String>>;

    /// Connect to `db` and run the sanity check (closing the connection before returning).
    fn verify<'a>(
        &'a self,
        plan: &'a RunPlan,
        db: &'a str,
        ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<String>>;
    /// A maintenance-DB connection on the target server (renames can't run from inside the
    /// target).
    fn maintenance<'a>(
        &'a self,
        target: &'a ConnectionId,
    ) -> BoxFuture<'a, AppResult<Box<dyn MaintenanceOps>>>;
    /// Is `db` on `conn` reachable right now (gates retry buttons)?
    fn probe<'a>(&'a self, conn: &'a ConnectionId, db: &'a str) -> BoxFuture<'a, AppResult<()>>;
    /// Get pgWhy's own connections to `dbs` on the target's server out of the way and keep
    /// new ones out until the token drops.
    fn quiesce<'a>(
        &'a self,
        target: &'a ConnectionId,
        dbs: Vec<String>,
    ) -> BoxFuture<'a, AppResult<QuiesceToken>>;

    /// Restore a plain-text `.sql` backup via `psql` into `into_db`.
    fn restore_plain_sql<'a>(
        &'a self,
        _plan: &'a RunPlan,
        _sql_path: &'a Path,
        _into_db: &'a str,
        _log: &'a Path,
        _ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<ToolStepDone>> {
        Box::pin(async move {
            Err(AppError::new(
                ErrorKind::ToolMissing,
                "plain .sql restore is not supported by this ops implementation",
            ))
        })
    }

    /// Take a pre-run safety backup of the target database (`in_place_target`).
    fn dump_target<'a>(
        &'a self,
        _plan: &'a RunPlan,
        _out: &'a Path,
        _log: &'a Path,
        _ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<DumpDone>> {
        Box::pin(async move {
            Err(AppError::new(
                ErrorKind::ToolMissing,
                "target pre-run backup is not supported by this ops implementation",
            ))
        })
    }

    /// Execute v2 compiled transform steps (and optionally verify steps inside the same transaction
    /// for in-place runs or dry-run rollback previews) against `db`.
    fn run_pipeline<'a>(
        &'a self,
        _plan: &'a RunPlan,
        _db: &'a str,
        _steps: &'a [CompiledPipelineStep],
        _dry_run: bool,
        _ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<PipelineRunDone>> {
        Box::pin(async move {
            Ok(PipelineRunDone {
                results: Vec::new(),
                output_tail: Vec::new(),
                any_mutated_outside_txn: false,
            })
        })
    }

    /// Evaluate v2 structured `Verify` assertions against `db`.
    fn run_verify_steps<'a>(
        &'a self,
        _plan: &'a RunPlan,
        _db: &'a str,
        _steps: &'a [CompiledPipelineStep],
        _ctx: &'a OpCtx,
    ) -> BoxFuture<'a, AppResult<PipelineRunDone>> {
        Box::pin(async move {
            Ok(PipelineRunDone {
                results: Vec::new(),
                output_tail: Vec::new(),
                any_mutated_outside_txn: false,
            })
        })
    }
}

/// Outcome of executing a batch of compiled v2 pipeline or verify steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineRunDone {
    pub results: Vec<crate::history::PipelineStepResult>,
    pub output_tail: Vec<String>,
    /// True if any step ran outside a transaction before failing (staging is mutated).
    pub any_mutated_outside_txn: bool,
}

/// Statements on the target server's maintenance database.
pub trait MaintenanceOps: Send + Sync {
    fn server_major(&self) -> u32;
    fn is_closed(&self) -> bool;
    fn databases(&self) -> BoxFuture<'_, AppResult<Vec<DbFact>>>;
    /// `CREATE DATABASE … TEMPLATE template0` with `locale` (or the server defaults).
    fn create_database<'a>(
        &'a self,
        name: &'a str,
        locale: Option<&'a LocaleSpec>,
    ) -> BoxFuture<'a, AppResult<()>>;
    fn set_comment<'a>(
        &'a self,
        db: &'a str,
        comment: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>>;
    /// `ALTER DATABASE … RENAME`. Sessions on `from` fail it with [`object_in_use`].
    fn rename_database<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, AppResult<()>>;
    /// `DROP DATABASE IF EXISTS`.
    fn drop_database<'a>(&'a self, name: &'a str) -> BoxFuture<'a, AppResult<()>>;
    fn prepared_xacts<'a>(&'a self, db: &'a str) -> BoxFuture<'a, AppResult<Vec<PreparedXact>>>;
    /// Sessions on `dbs`, excluding this connection.
    fn sessions<'a>(&'a self, dbs: &'a [String]) -> BoxFuture<'a, AppResult<Vec<SessionInfo>>>;
    /// `pg_terminate_backend` every session on `dbs`; returns how many were signalled.
    fn terminate<'a>(&'a self, dbs: &'a [String]) -> BoxFuture<'a, AppResult<u32>>;
}

/// SQLSTATE 55006: "database … is being accessed by other users".
pub const SQLSTATE_OBJECT_IN_USE: &str = "55006";

/// Whether an error is the server refusing a rename/drop because sessions are attached.
pub fn object_in_use(err: &AppError) -> bool {
    err.data
        .as_ref()
        .and_then(|d| d.get("sqlstate"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| s == SQLSTATE_OBJECT_IN_USE)
}

/// The error a fake should return for an in-use database (mirrors the server's).
pub fn object_in_use_error(db: &str) -> AppError {
    AppError::new(
        ErrorKind::Sql,
        format!("database \"{db}\" is being accessed by other users"),
    )
    .with_data(serde_json::json!({ "sqlstate": SQLSTATE_OBJECT_IN_USE }))
}

#[cfg(test)]
mod redact_tests {
    use super::*;
    use pgwhy_core::secret::Secret;

    #[test]
    fn secrets_are_masked_in_every_form_they_can_appear() {
        let s = [Secret::new("s3cr'et\\x")];
        let t = redact_secrets("bad: s3cr'et\\x / s3cr''et\\x / s3cr''et\\\\x", &s);
        assert!(!t.contains("s3cr"), "{t}");
        assert_eq!(t.matches(REDACTED).count(), 3);
    }

    #[test]
    fn short_secrets_are_masked_only_where_they_stand_alone() {
        let s = [Secret::new("ab")];
        assert_eq!(
            redact_secrets("table abc, key (ab) and 'ab'", &s),
            format!("table abc, key ({REDACTED}) and '{REDACTED}'")
        );
        assert_eq!(redact_secrets("anything", &[Secret::new("")]), "anything");
    }

    #[test]
    fn errors_are_masked_in_message_detail_and_data() {
        let e = AppError::new(ErrorKind::ToolFailed, "failed on hunter22x")
            .with_detail("DETAIL: Key (pw)=(hunter22x) exists")
            .with_data(serde_json::json!({ "output_tail": ["hunter22x"] }));
        let e = redact_error(e, &[Secret::new("hunter22x")]);
        let all = serde_json::to_string(&e).unwrap();
        assert!(!all.contains("hunter22x"), "{all}");
    }
}
