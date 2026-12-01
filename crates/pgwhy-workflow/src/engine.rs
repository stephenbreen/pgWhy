//! The Refresh run state machine and the engine API the app wires to.
//!
//! Flow: [`Engine::preflight`] runs the gate sequence and parks a *ticket* (resolved plan +
//! run lock) → the UI shows the single confirmation → [`Engine::start`] spawns the run on a
//! tokio task that emits [`RunEvent`]s and persists the [`RunRecord`] at every step boundary
//! and before every swap rename. Failures land in a terminal state with a live re-inventory
//! and a state-aware action set; [`Engine::retry`], [`Engine::perform`] and
//! [`Engine::reinventory`] act on records afterwards. [`Engine::shutdown`] is the app-quit
//! hook (`Interrupted`, `renames_completed` recorded); [`Engine::mark_stale_interrupted`] is
//! the startup hook for records a crash left `running`.
//!
//! Cancel kills the active child / cancels the active statement, and is refused only while the
//! swap is between its two renames (the outage window — finishing is the safe exit).

use crate::definition::{RefreshWorkflow, ReplaceStrategy, ScriptMode, WorkflowStore};
use crate::history::*;
use crate::lock::{RunLockGuard, RunLocks};
use crate::ops::*;
use crate::preflight::{self, PreflightReport};
use crate::real::{RealDeps, RealOps};
use crate::retry;
use crate::staging::{self, now_rfc3339, Marker, MarkerRole};
use crate::swap::SwapWindow;
use pgwhy_core::config::{ConnectionId, ServerKey};
use pgwhy_core::{AppError, AppResult, ErrorClass, ErrorKind};
use pgwhy_pgtools::FailureCause;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;

/// Engine settings.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Run records (`<id>.json`) and logs (`<id>/`).
    pub runs_dir: PathBuf,
    /// Backups go to `<backup_root>/<workflow-id>/`.
    pub backup_root: PathBuf,
    /// Backups kept per workflow besides those protected for retry (an app setting).
    pub retention_keep: usize,
    /// How long the swap waits for sessions to end (terminate + poll) before failing
    /// retryably with the blocking sessions named.
    pub session_drain_timeout: Duration,
    /// A preflight ticket not confirmed within this long must be re-checked.
    pub ticket_ttl: Duration,
    /// When set, a successful run marks the stored workflow `has_succeeded`, and a confirmed
    /// "remember" is saved to it.
    pub workflows: Option<WorkflowStore>,
}

impl EngineConfig {
    pub fn new(runs_dir: impl Into<PathBuf>, backup_root: impl Into<PathBuf>) -> Self {
        Self {
            runs_dir: runs_dir.into(),
            backup_root: backup_root.into(),
            retention_keep: 3,
            session_drain_timeout: Duration::from_secs(10),
            ticket_ttl: Duration::from_secs(15 * 60),
            workflows: None,
        }
    }
}

/// Live run events, in order, for one run. Serialized with an `event` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum RunEvent {
    RunStarted {
        run_id: RunId,
        record: Box<RunRecord>,
    },
    StepStarted {
        run_id: RunId,
        step: StepId,
        label: String,
    },
    Progress {
        run_id: RunId,
        step: StepId,
        progress: StepProgress,
    },
    Output {
        run_id: RunId,
        step: StepId,
        line: String,
    },
    SwapPhase {
        run_id: RunId,
        phase: SwapPhase,
        renames_completed: u8,
    },
    StepFinished {
        run_id: RunId,
        step: StepId,
        status: StepStatus,
        duration_ms: u64,
        error: Option<AppError>,
    },
    RunFinished {
        run_id: RunId,
        status: RunStatus,
        record: Box<RunRecord>,
    },
}

/// Where a run's events go (e.g. a Tauri `Channel`).
pub type EventSink = Arc<dyn Fn(RunEvent) + Send + Sync>;

/// The user's answer to the confirmation, plus optional Workflows v2 runtime inputs.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRequest {
    /// `PreflightReport.confirmation.fingerprint` — proves the user confirmed this plan.
    pub fingerprint: String,
    /// Remember this confirmation (honoured only for Local targets after a first success).
    #[serde(default)]
    pub remember: bool,
    /// Exact target database name — required by the backend on Staging and Production targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_name: Option<String>,
    /// Non-secret runtime parameter values (`{{param_name}}`).
    #[serde(default)]
    pub params: HashMap<String, String>,
    /// Secret runtime parameter values — bound in memory only, never persisted or logged.
    #[serde(default)]
    pub secret_params: HashMap<String, String>,
    /// Override `pause_before_swap` for this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_before_swap: Option<bool>,
    /// Run an `in_place_target` workflow as a rolled-back Dry Run.
    #[serde(default)]
    pub dry_run: bool,
}

impl std::fmt::Debug for StartRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartRequest")
            .field("fingerprint", &self.fingerprint)
            .field("remember", &self.remember)
            .field("typed_name", &self.typed_name)
            .field("params", &self.params)
            .field(
                "secret_params",
                &format!("<{} secret(s) redacted>", self.secret_params.len()),
            )
            .field("pause_before_swap", &self.pause_before_swap)
            .field("dry_run", &self.dry_run)
            .finish()
    }
}

struct ActiveRun {
    cancel: RunCancel,
    in_window: SwapWindow,
    done: watch::Receiver<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

/// A one-off operation in flight (restore, create, rename, drop), as shutdown sees it.
struct ActiveOp {
    cancel: RunCancel,
    window: SwapWindow,
    done: watch::Receiver<bool>,
}

/// Registration of a running one-off operation. Dropping it removes the operation from the
/// registry and tells shutdown it has finished, so hold it until the final record is saved.
pub(crate) struct OpGuard {
    ops: Arc<Mutex<HashMap<RunId, ActiveOp>>>,
    id: RunId,
    window: SwapWindow,
    cancel: RunCancel,
    done: watch::Sender<bool>,
}

impl OpGuard {
    /// The operation's swap window, shared with [`Engine::cancel_operation`] and shutdown.
    pub(crate) fn window(&self) -> &SwapWindow {
        &self.window
    }

    pub(crate) fn cancel(&self) -> &RunCancel {
        &self.cancel
    }

    /// Stop before a step that has not started if cancelled (the user, or the app quitting).
    pub(crate) fn check(&self) -> AppResult<()> {
        if self.cancel.is_cancelled() {
            return Err(AppError::new(
                ErrorKind::Cancelled,
                "the operation was cancelled",
            ));
        }
        Ok(())
    }
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        lock(&self.ops).remove(&self.id);
        let _ = self.done.send(true);
    }
}

struct Ticket {
    plan: RunPlan,
    lock: RunLockGuard,
    created: Instant,
    can_remember: bool,
}

pub(crate) struct Inner {
    pub(crate) config: EngineConfig,
    pub(crate) ops: Arc<dyn RefreshOps>,
    pub(crate) real: Option<Arc<RealDeps>>,
    pub(crate) history: HistoryStore,
    pub(crate) locks: RunLocks,
    // Run state below is shared by an engine and the ones [`Engine::rebuilt`] from it, so a
    // settings change never hands out a second, empty lock table or loses a run's cancel handle.
    tickets: Arc<Mutex<HashMap<String, Ticket>>>,
    active: Arc<Mutex<HashMap<RunId, ActiveRun>>>,
    /// One-off operations in flight (restore, create, rename, drop), keyed by their record id.
    operation_cancels: Arc<Mutex<HashMap<RunId, ActiveOp>>>,
    shutting_down: Arc<AtomicBool>,
}

/// The Refresh engine. Cheap to clone; clones share state.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

fn refused_in_window() -> AppError {
    AppError::new(
        ErrorKind::Refused,
        "the swap is between its two renames; stopping now would leave no database under the target name — it finishes in a moment",
    )
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Engine {
    /// The production engine over the app's connection manager, tunnels, script library and
    /// discovered pg tools.
    pub fn new(config: EngineConfig, deps: RealDeps) -> Self {
        let deps = Arc::new(deps);
        let ops: Arc<dyn RefreshOps> = Arc::new(RealOps::new(deps.clone()));
        Self::with_ops(config, ops, Some(deps))
    }

    /// An engine over custom ops (tests: a scripted fake, or real ops wrapped to inject
    /// failures). Without `real`, [`Engine::preflight`] is unavailable and runs start from a
    /// hand-built plan via [`Engine::start_plan`].
    pub fn with_ops(
        config: EngineConfig,
        ops: Arc<dyn RefreshOps>,
        real: Option<Arc<RealDeps>>,
    ) -> Self {
        Self::from_parts(config, ops, real, None)
    }

    /// A production engine over new settings (backup folder, retention, tool folders) that
    /// shares this engine's run state: per-server locks, pending confirmations, active runs and
    /// operation cancels. Work already in flight keeps the engine it began on, and still
    /// excludes — and can be cancelled through — the new one.
    pub fn rebuilt(&self, config: EngineConfig, deps: RealDeps) -> Self {
        let deps = Arc::new(deps);
        let ops: Arc<dyn RefreshOps> = Arc::new(RealOps::new(deps.clone()));
        self.rebuilt_with_ops(config, ops, Some(deps))
    }

    /// [`Engine::rebuilt`] over custom ops (tests), as [`Engine::with_ops`] is to [`Engine::new`].
    pub fn rebuilt_with_ops(
        &self,
        config: EngineConfig,
        ops: Arc<dyn RefreshOps>,
        real: Option<Arc<RealDeps>>,
    ) -> Self {
        Self::from_parts(config, ops, real, Some(&self.inner))
    }

    fn from_parts(
        config: EngineConfig,
        ops: Arc<dyn RefreshOps>,
        real: Option<Arc<RealDeps>>,
        share: Option<&Inner>,
    ) -> Self {
        let history = HistoryStore::new(config.runs_dir.clone());
        Self {
            inner: Arc::new(Inner {
                config,
                ops,
                real,
                history,
                locks: share.map(|s| s.locks.clone()).unwrap_or_default(),
                tickets: share.map(|s| s.tickets.clone()).unwrap_or_default(),
                active: share.map(|s| s.active.clone()).unwrap_or_default(),
                operation_cancels: share
                    .map(|s| s.operation_cancels.clone())
                    .unwrap_or_default(),
                shutting_down: share.map(|s| s.shutting_down.clone()).unwrap_or_default(),
            }),
        }
    }

    pub fn history(&self) -> &HistoryStore {
        &self.inner.history
    }

    pub fn locks(&self) -> &RunLocks {
        &self.inner.locks
    }

    pub fn config(&self) -> &EngineConfig {
        &self.inner.config
    }

    // ------------------------------------------------------------------ preflight / start

    fn real(&self) -> AppResult<Arc<RealDeps>> {
        self.inner
            .real
            .clone()
            .ok_or_else(|| AppError::internal("preflight needs the real engine dependencies"))
    }

    fn prune_tickets(&self) {
        let ttl = self.inner.config.ticket_ttl;
        lock(&self.inner.tickets).retain(|_, t| t.created.elapsed() < ttl);
    }

    fn park(&self, report: &mut PreflightReport, parked: Option<(RunPlan, RunLockGuard, bool)>) {
        if let Some((plan, lock_guard, can_remember)) = parked {
            let id = uuid::Uuid::new_v4().to_string();
            report.ticket = Some(id.clone());
            lock(&self.inner.tickets).insert(
                id,
                Ticket {
                    plan,
                    lock: lock_guard,
                    created: Instant::now(),
                    can_remember,
                },
            );
        }
    }

    /// Run the gate sequence for `workflow` (nothing destructive). On success the report
    /// carries a `ticket` and the `confirmation` to show; the target server stays locked for
    /// this ticket until [`start`](Self::start), [`discard_preflight`](Self::discard_preflight)
    /// or expiry. `caller_warnings` (open transactions, pending grid edits the UI knows of)
    /// are added to the confirmation.
    pub async fn preflight(
        &self,
        workflow: &RefreshWorkflow,
        caller_warnings: Vec<String>,
    ) -> PreflightReport {
        self.preflight_with_options(
            workflow,
            &preflight::PreflightOptions::default(),
            caller_warnings,
        )
        .await
    }

    /// Workflows v2 preflight accepting runtime parameter values, archive path, pause-before-swap,
    /// and dry-run options.
    pub async fn preflight_with_options(
        &self,
        workflow: &RefreshWorkflow,
        opts: &preflight::PreflightOptions,
        caller_warnings: Vec<String>,
    ) -> PreflightReport {
        self.prune_tickets();
        // A new preflight of the same workflow replaces its pending ticket (and lock).
        lock(&self.inner.tickets).retain(|_, t| t.plan.workflow.id != workflow.id);
        let deps = match self.real() {
            Ok(d) => d,
            Err(e) => return PreflightReport::refused_early(workflow, e),
        };
        let (mut report, parked) =
            preflight::run(&deps, &self.inner, workflow, caller_warnings, None, opts).await;
        self.park(&mut report, parked);
        report
    }

    /// Prepare a retry of a failed/cancelled/paused/interrupted run from `from` (retry matrix).
    pub async fn retry(
        &self,
        run_id: &RunId,
        from: StepId,
        caller_warnings: Vec<String>,
    ) -> PreflightReport {
        self.retry_with_options(
            run_id,
            from,
            &preflight::PreflightOptions::default(),
            caller_warnings,
        )
        .await
    }

    /// Workflows v2 retry preflight with optional runtime options.
    pub async fn retry_with_options(
        &self,
        run_id: &RunId,
        from: StepId,
        opts: &preflight::PreflightOptions,
        caller_warnings: Vec<String>,
    ) -> PreflightReport {
        self.prune_tickets();
        let deps = match self.real() {
            Ok(d) => d,
            Err(e) => return PreflightReport::refused_bare(e),
        };
        let rec = match self.retry_record(run_id) {
            Ok(r) => r,
            Err(e) => return PreflightReport::refused_bare(e),
        };
        let workflow = match self.current_workflow(&rec) {
            Ok(w) => w,
            Err(e) => return PreflightReport::refused_bare(e),
        };
        lock(&self.inner.tickets).retain(|_, t| t.plan.workflow.id != workflow.id);
        let probe_src = matches!(
            rec.source_mode,
            None | Some(crate::pipeline::WorkflowSource::FromRemoteDb { .. })
        );
        let inv = scan_inventory(&*self.inner.ops, &rec, None, probe_src).await;
        let offer = match retry::plan_retry(&rec, from, Some(&inv)) {
            Ok(o) => o,
            Err(e) => {
                let mut rep = PreflightReport::refused_early(&workflow, e);
                rep.checks.insert(
                    0,
                    preflight::PreflightCheck::fail(
                        "retry",
                        "Retry prerequisites",
                        rep.refused
                            .as_ref()
                            .map(|e| e.message.clone())
                            .unwrap_or_default(),
                        None,
                    ),
                );
                return rep;
            }
        };
        // A retry that skips the transforms and reuses staging is only sound while the
        // transform steps are the ones that built that staging. When they changed, re-restore a
        // fresh staging database from the kept backup and run the current steps instead.
        let mut caller_warnings = caller_warnings;
        let mut offer = offer;
        if offer.reuses_work_db && offer.begins_at > StepId::PostRestore {
            let now = match retry::pipeline_pins(&workflow, Some(&*deps.scripts)) {
                Ok((_, t)) => t,
                Err(e) => return PreflightReport::refused_early(&workflow, e),
            };
            if now != rec.transforms_hash {
                if let Some(why) = retry::backup_problem(&rec) {
                    let e = AppError::new(
                        ErrorKind::Refused,
                        "the workflow's transform steps changed since this run, so its staging database can't be reused",
                    )
                    .with_hint(format!(
                        "re-running them needs the backup, but {why}; re-dump from scratch instead"
                    ));
                    return PreflightReport::refused_early(&workflow, e);
                }
                caller_warnings.push(
                    "The workflow's transform steps changed since this run, so staging is restored again from the kept backup and the current steps run on it."
                        .into(),
                );
                offer = crate::history::RetryOffer {
                    from: offer.from,
                    begins_at: StepId::CreateDatabase,
                    reuses_backup: true,
                    reuses_work_db: false,
                };
            }
        }
        // A kept backup or staging database is only as fresh as its run: a newer successful
        // refresh of this workflow would be overwritten with older data. Re-dumping is safe.
        if offer.reuses_backup || offer.reuses_work_db {
            let all = self
                .inner
                .history
                .list(Some(&workflow.id))
                .unwrap_or_default();
            if let Some(newer) = retry::superseded_by(&rec, &all) {
                let e = retry::superseded_refusal(&rec, newer);
                let mut rep = PreflightReport::refused_early(&workflow, e);
                rep.checks.insert(
                    0,
                    preflight::PreflightCheck::fail(
                        "retry",
                        "Retry prerequisites",
                        rep.refused
                            .as_ref()
                            .map(|e| e.message.clone())
                            .unwrap_or_default(),
                        None,
                    ),
                );
                return rep;
            }
        }
        let ctx = preflight::RetryContext {
            record: rec,
            offer,
            inventory: inv,
        };
        let (mut report, parked) = preflight::run(
            &deps,
            &self.inner,
            &workflow,
            caller_warnings,
            Some(ctx),
            opts,
        )
        .await;
        self.park(&mut report, parked);
        report
    }

    fn retry_record(&self, run_id: &RunId) -> AppResult<RunRecord> {
        if self.is_running(run_id) {
            return Err(AppError::new(
                ErrorKind::Refused,
                "that run is still running",
            ));
        }
        self.inner.history.load(run_id)
    }

    /// The workflow as it is now, refusing when what the run vouched for changed.
    fn current_workflow(&self, rec: &RunRecord) -> AppResult<RefreshWorkflow> {
        let Some(store) = &self.inner.config.workflows else {
            return Err(AppError::internal("retry needs the workflow store"));
        };
        let wf = store.get(&rec.workflow_id)?;
        let same_target = wf.target.connection == rec.target.connection_id
            && wf.target.database == rec.target.database
            && wf.options.strategy == rec.strategy;
        let same_source = match wf.effective_source() {
            crate::pipeline::WorkflowSource::FromRemoteDb { source } => {
                source.connection == rec.source.connection_id
                    && source.database == rec.source.database
            }
            _ => true,
        };
        if !same_target || !same_source {
            return Err(AppError::new(
                ErrorKind::Refused,
                "the workflow's source, target or strategy changed since this run; start a new run instead",
            ));
        }
        Ok(wf)
    }

    /// Release a pending preflight ticket (the user closed the confirmation).
    pub fn discard_preflight(&self, ticket: &str) {
        lock(&self.inner.tickets).remove(ticket);
    }

    /// Start a confirmed run. Errors when the ticket expired, the fingerprint doesn't match
    /// the preflighted plan, a Staging/Production target lacks exact typed-name confirmation,
    /// or required runtime parameters/secrets are missing.
    pub async fn start(
        &self,
        ticket: &str,
        request: StartRequest,
        sink: EventSink,
    ) -> AppResult<RunId> {
        let t = lock(&self.inner.tickets).remove(ticket).ok_or_else(|| {
            AppError::new(ErrorKind::Refused, "this confirmation has expired")
                .with_hint("run the workflow again")
        })?;
        if t.created.elapsed() >= self.inner.config.ticket_ttl {
            return Err(
                AppError::new(ErrorKind::Refused, "this confirmation has expired")
                    .with_hint("run the workflow again"),
            );
        }
        // Everything that can refuse runs against a copy of the plan first. A refusal (wrong
        // typed name, missing secret, scripts changed) hands the ticket back, still holding the
        // run lock and the plan as preflighted, so the user can fix it and confirm again; only a
        // run that actually starts consumes it.
        let plan = match self.prepare_start(&t, &request) {
            Ok(p) => p,
            Err(e) => {
                lock(&self.inner.tickets).insert(ticket.to_string(), t);
                return Err(e);
            }
        };
        let mut t = t;
        t.plan = plan;
        if request.remember && t.can_remember {
            if let Some(store) = &self.inner.config.workflows {
                if let Ok(mut wf) = store.get(&t.plan.workflow.id) {
                    wf.remembered_confirmation = Some(crate::definition::RememberedConfirmation {
                        fingerprint: t.plan.fingerprint.clone(),
                        remembered_at: now_rfc3339(),
                    });
                    if let Err(e) = store.save(&wf) {
                        tracing::warn!(error = %e, "could not save the remembered confirmation");
                    }
                }
            }
        }
        self.spawn(t.plan, t.lock, sink)
    }

    /// Validate a start request against a ticket and return the plan to run, without consuming
    /// anything.
    fn prepare_start(&self, t: &Ticket, request: &StartRequest) -> AppResult<RunPlan> {
        let mut plan = t.plan.clone();
        if request.fingerprint != plan.fingerprint {
            return Err(AppError::new(
                ErrorKind::Refused,
                "the confirmation does not match the checked plan; run the workflow again",
            ));
        }
        // Backend-enforced exact typed database-name confirmation on Staging and Production.
        if matches!(
            plan.target.env_tag,
            pgwhy_core::config::EnvTag::Staging | pgwhy_core::config::EnvTag::Production
        ) {
            let ctx = crate::destructive::DestructiveContext::new(
                plan.target.server_key(),
                plan.target.name.clone(),
                plan.target_db(),
                plan.target.env_tag,
                format!("workflow \"{}\"", plan.workflow.name),
            );
            crate::destructive::require_typed_name(
                &ctx,
                request.typed_name.as_deref().unwrap_or(""),
            )?;
        }
        if let Some(pause) = request.pause_before_swap {
            if !plan.workflow.is_in_place()
                && plan.workflow.options.strategy == ReplaceStrategy::StagingSwap
            {
                plan.pause_before_swap = pause;
            }
        }
        if request.dry_run {
            if !plan.workflow.is_in_place() {
                return Err(AppError::new(
                    ErrorKind::Refused,
                    "dry run is only supported for in-place workflows",
                ));
            }
            plan.dry_run = true;
            plan.pre_run_backup = false;
        }
        // Compile v2 pipeline steps with runtime parameters + in-memory-only secrets.
        if !plan.workflow.steps.is_empty() {
            let scripts_src = self
                .inner
                .real
                .as_ref()
                .map(|r| &*r.scripts as &dyn crate::real::ScriptSource);
            if let Some(pin) = &plan.pipeline_pin {
                let (now, _) = crate::retry::pipeline_pins(&plan.workflow, scripts_src)?;
                if now.as_ref() != Some(pin) {
                    return Err(AppError::new(
                        ErrorKind::Refused,
                        "the workflow's scripts changed since you confirmed; re-check the workflow before running it",
                    )
                    .with_hint("run the check again to see the current steps"));
                }
            }
            let secrets_map: HashMap<String, pgwhy_core::secret::Secret> = request
                .secret_params
                .iter()
                .map(|(k, v)| (k.clone(), pgwhy_core::secret::Secret::new(v.clone())))
                .collect();
            plan.secret_values = secrets_map.values().cloned().collect();
            let exec_mode = crate::compiler::CompileMode::Execute {
                values: &request.params,
                secrets: &secrets_map,
            };
            let preview_mode = crate::compiler::CompileMode::Preview {
                values: &request.params,
            };
            let mut compiled_pipeline = Vec::new();
            for step in &plan.workflow.steps {
                if !step.enabled {
                    continue;
                }
                let exec_step = crate::compiler::compile_step(
                    step,
                    &plan.workflow.parameters,
                    &exec_mode,
                    scripts_src,
                )?;
                if !exec_step.problems.is_empty() {
                    return Err(AppError::new(
                        ErrorKind::Refused,
                        format!(
                            "step \"{}\" cannot run: {}",
                            step.name,
                            exec_step.problems.join("; ")
                        ),
                    ));
                }
                let preview_step = crate::compiler::compile_step(
                    step,
                    &plan.workflow.parameters,
                    &preview_mode,
                    scripts_src,
                )?;
                let exec = match &step.kind {
                    crate::pipeline::StepKind::Verify { assertion } => CompiledExec::Verify {
                        assertion: assertion.clone(),
                        sql: exec_step.sql,
                        preview_sql: preview_step.sql,
                    },
                    _ => CompiledExec::Sql {
                        sql: exec_step.sql,
                        preview_sql: preview_step.sql,
                    },
                };
                compiled_pipeline.push(CompiledPipelineStep {
                    step_id: step.id.clone(),
                    step_name: step.name.clone(),
                    no_transaction: step.no_transaction,
                    exec,
                });
            }
            // `secrets_map` drops here, zeroing its temporary copies via `Secret::drop`.
            plan.pipeline = compiled_pipeline;
        }
        Ok(plan)
    }

    /// Start a run from an already-resolved plan, taking the run lock (tests / fakes).
    pub fn start_plan(&self, plan: RunPlan, sink: EventSink) -> AppResult<RunId> {
        let guard = self.inner.locks.try_acquire(
            &plan.target.server_key(),
            format!("the Refresh \"{}\"", plan.workflow.name),
        )?;
        self.spawn(plan, guard, sink)
    }

    fn spawn(&self, plan: RunPlan, guard: RunLockGuard, sink: EventSink) -> AppResult<RunId> {
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Err(AppError::new(ErrorKind::Refused, "pgWhy is quitting"));
        }
        // The ids become file names (record, log folder, backup folder).
        plan.run_id.validate()?;
        plan.workflow.id.validate()?;
        let run_id = plan.run_id.clone();
        let cancel = RunCancel::new();
        let in_window = SwapWindow::default();
        let (done_tx, done_rx) = watch::channel(false);
        let mut runner = Runner::new(
            self.inner.clone(),
            plan,
            sink,
            cancel.clone(),
            in_window.clone(),
        );
        runner.save_quiet();
        let inner = self.inner.clone();
        let id = run_id.clone();
        // Hold the active-map lock across spawn so the task can't finish (and remove itself)
        // before it is registered.
        let mut active = lock(&self.inner.active);
        let task = tokio::spawn(async move {
            let _guard = guard;
            runner.execute().await;
            drop(_guard);
            lock(&inner.active).remove(&id);
            let _ = done_tx.send(true);
        });
        active.insert(
            run_id.clone(),
            ActiveRun {
                cancel,
                in_window,
                done: done_rx,
                task: Some(task),
            },
        );
        Ok(run_id)
    }

    // ------------------------------------------------------------------ live runs

    pub fn is_running(&self, run_id: &RunId) -> bool {
        lock(&self.inner.active).contains_key(run_id)
    }

    pub fn active_runs(&self) -> Vec<RunId> {
        lock(&self.inner.active).keys().cloned().collect()
    }

    /// Cancel a run: kills the active pg_dump/pg_restore or cancels the active statement.
    /// Refused between the swap's two renames.
    pub fn cancel(&self, run_id: &RunId) -> AppResult<()> {
        let active = lock(&self.inner.active);
        let run = active
            .get(run_id)
            .ok_or_else(|| AppError::new(ErrorKind::Refused, "that run is not running"))?;
        // Settled together with the swap's entry into the window: either the swap sees this
        // cancel, or it is refused here — never acknowledged and then ignored.
        if !run.in_window.cancel(&run.cancel) {
            return Err(refused_in_window());
        }
        Ok(())
    }

    /// Wait for a run to finish and return its record.
    pub async fn wait(&self, run_id: &RunId) -> AppResult<RunRecord> {
        let rx = lock(&self.inner.active).get(run_id).map(|r| r.done.clone());
        if let Some(mut rx) = rx {
            let _ = rx.wait_for(|d| *d).await;
        }
        self.inner.history.load(run_id)
    }

    /// App-quit hook: cancel every run (except one inside the rename window, which gets the
    /// grace period to finish), wait up to `grace`, then stop whatever is left. Every stopped
    /// run is recorded `Interrupted` with `renames_completed` as persisted.
    pub async fn shutdown(&self, grace: Duration) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        lock(&self.inner.tickets).clear();
        // One-off operations too: an operation inside its rename window is left to finish within
        // the grace period; the rest are cancelled. Create/rename/drop have nothing to cancel
        // but are waited for the same way.
        let ops: Vec<(RunId, watch::Receiver<bool>)> = lock(&self.inner.operation_cancels)
            .iter()
            .map(|(id, op)| {
                let _ = op.window.cancel(&op.cancel);
                (id.clone(), op.done.clone())
            })
            .collect();
        let runs: Vec<(RunId, watch::Receiver<bool>)> = {
            let active = lock(&self.inner.active);
            active
                .iter()
                .map(|(id, r)| {
                    let _ = r.in_window.cancel(&r.cancel);
                    (id.clone(), r.done.clone())
                })
                .collect()
        };
        let deadline = tokio::time::Instant::now() + grace;
        for (_, mut rx) in runs.iter().cloned().chain(ops.iter().cloned()) {
            let _ = tokio::time::timeout_at(deadline, rx.wait_for(|d| *d)).await;
        }
        for (id, _) in runs {
            let task = lock(&self.inner.active)
                .get_mut(&id)
                .and_then(|r| r.task.take());
            let Some(task) = task else { continue };
            task.abort();
            let _ = task.await;
            lock(&self.inner.active).remove(&id);
            if let Ok(mut rec) = self.inner.history.load(&id) {
                if !rec.status.is_terminal() {
                    mark_interrupted(&mut rec, "pgWhy quit while the run was in progress");
                    let _ = self.inner.history.save(&rec);
                }
            }
        }
        // An operation still running after the grace period runs inside its caller's task, which
        // cannot be stopped from here: record it Interrupted as persisted (its swap state keeps
        // what recovery needs).
        for (id, _) in ops {
            if !lock(&self.inner.operation_cancels).contains_key(&id) {
                continue;
            }
            if let Ok(mut rec) = self.inner.history.load_operation(&id) {
                if !rec.status.is_terminal() {
                    rec.mark_interrupted("pgWhy quit while the operation was in progress");
                    let _ = self.inner.history.save_operation(&rec);
                }
            }
        }
    }

    /// Whether [`Engine::shutdown`] has begun.
    pub(crate) fn is_shutting_down(&self) -> bool {
        self.inner.shutting_down.load(Ordering::SeqCst)
    }

    /// Startup hook: records still `running` (a crash or kill) become `Interrupted`. Their
    /// actions are recorded-state-only until [`reinventory`](Self::reinventory) scans live.
    pub fn mark_stale_interrupted(&self) -> AppResult<Vec<RunId>> {
        let mut out = Vec::new();
        for mut rec in self.inner.history.list(None)? {
            if rec.status == RunStatus::Running && !self.is_running(&rec.run_id) {
                mark_interrupted(
                    &mut rec,
                    "pgWhy stopped unexpectedly while the run was in progress",
                );
                self.inner.history.save(&rec)?;
                out.push(rec.run_id);
            }
        }
        for mut rec in self.inner.history.list_operations()? {
            if rec.status == RunStatus::Running && !self.is_running(&rec.id) {
                rec.mark_interrupted(
                    "pgWhy stopped unexpectedly while the operation was in progress",
                );
                self.inner.history.save_operation(&rec)?;
                out.push(rec.id);
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ records & actions

    pub fn get_run(&self, run_id: &RunId) -> AppResult<RunRecord> {
        self.inner.history.load(run_id)
    }

    pub fn list_runs(
        &self,
        workflow: Option<&crate::definition::WorkflowId>,
    ) -> AppResult<Vec<RunRecord>> {
        self.inner.history.list(workflow)
    }

    /// The target server's maintenance-database handle, for the lifecycle verbs.
    pub(crate) async fn maintenance(
        &self,
        connection_id: &pgwhy_core::config::ConnectionId,
    ) -> AppResult<Box<dyn crate::ops::MaintenanceOps>> {
        self.inner.ops.maintenance(connection_id).await
    }

    /// The ops layer (tool restore/verify/maintenance, quiesce) for verbs outside the Refresh
    /// state machine.
    pub(crate) fn refresh_ops(&self) -> Arc<dyn crate::ops::RefreshOps> {
        self.inner.ops.clone()
    }

    /// Register a running one-off operation so the UI can cancel it by record id and shutdown
    /// can wait for it. Hold the guard until the operation's final record is saved.
    pub(crate) fn begin_operation(&self, id: &RunId, cancel: crate::ops::RunCancel) -> OpGuard {
        let window = SwapWindow::default();
        let (done_tx, done_rx) = watch::channel(false);
        lock(&self.inner.operation_cancels).insert(
            id.clone(),
            ActiveOp {
                cancel: cancel.clone(),
                window: window.clone(),
                done: done_rx,
            },
        );
        OpGuard {
            ops: self.inner.operation_cancels.clone(),
            id: id.clone(),
            window,
            cancel,
            done: done_tx,
        }
    }

    /// Whether a one-off operation (a restore, create, rename or drop) is running.
    pub fn has_active_operations(&self) -> bool {
        !lock(&self.inner.operation_cancels).is_empty()
    }

    /// Cancel a running one-off operation. `Ok(false)` when none is running under `id`;
    /// `Err(Refused)` while its swap is between the two renames (it finishes in a moment).
    pub fn cancel_operation(&self, id: &RunId) -> AppResult<bool> {
        match lock(&self.inner.operation_cancels).get(id) {
            Some(op) if op.window.cancel(&op.cancel) => Ok(true),
            Some(_) => Err(refused_in_window()),
            None => Ok(false),
        }
    }

    /// Refresh runs and one-off operations in one timeline, newest first.
    pub fn list_history(&self) -> AppResult<Vec<HistoryEntry>> {
        self.inner.history.list_entries()
    }

    /// One operation record, by id.
    pub fn get_operation(&self, id: &RunId) -> AppResult<OperationRecord> {
        self.inner.history.load_operation(id)
    }

    /// Persist an operation record (callers rewrite it at every step boundary, exactly like a run
    /// record, so a crash leaves the last truth on disk).
    pub fn save_operation(&self, rec: &OperationRecord) -> AppResult<()> {
        self.inner.history.save_operation(rec)?;
        if rec.status.is_terminal() {
            prune_history(&self.inner.history);
        }
        Ok(())
    }

    /// Every operation record on disk, newest first.
    pub fn list_operations(&self) -> AppResult<Vec<OperationRecord>> {
        self.inner.history.list_operations()
    }

    /// Fresh live inventory of the target server (and a source reachability probe) for a
    /// finished run; updates and persists its inventory, headline and action set.
    pub async fn reinventory(&self, run_id: &RunId) -> AppResult<RunRecord> {
        let mut rec = self.retry_record(run_id)?;
        let inv = scan_inventory(&*self.inner.ops, &rec, None, rec.status.is_failure()).await;
        // The scan is slow and runs unlocked, so `perform` may have saved this record meanwhile.
        // Saving our stale copy would clobber that. Take the server lock, re-load the record and
        // apply the inventory to the fresh copy. If the lock is busy, someone is working on this
        // server: hand back the refreshed view without writing it.
        match self.inner.locks.try_acquire(
            &rec.target.server_key,
            format!("inventory of run {}", rec.run_id),
        ) {
            Ok(_guard) => {
                let mut fresh = self.retry_record(run_id)?;
                apply_inventory(&mut fresh, inv);
                self.inner.history.save(&fresh)?;
                Ok(fresh)
            }
            Err(_) => {
                apply_inventory(&mut rec, inv);
                Ok(rec)
            }
        }
    }

    /// Perform a cleanup/recovery action on a finished run (drop/keep staging, drop `_old`,
    /// roll back or complete an interrupted swap). The action must be in the record's live
    /// action set; it runs under the target server's run lock.
    ///
    /// Staging and Production targets need the typed database name, as `start` does; use
    /// [`Engine::perform_confirmed`] to supply it. Without one those actions are refused (keeping
    /// staging needs no confirmation).
    pub async fn perform(&self, run_id: &RunId, action: ActionKind) -> AppResult<RunRecord> {
        self.perform_confirmed(run_id, action, None).await
    }

    /// [`Engine::perform`] with the exact target database name the user typed. Drop staging,
    /// drop old, roll back and complete swap touch real databases, so a target tagged Staging or
    /// Production (per the saved connection now, or as recorded at run time, whichever is
    /// stricter) must be confirmed the way starting a run is.
    pub async fn perform_confirmed(
        &self,
        run_id: &RunId,
        action: ActionKind,
        typed_name: Option<&str>,
    ) -> AppResult<RunRecord> {
        if action == ActionKind::Retry {
            return Err(AppError::new(ErrorKind::Refused, "use retry for retries"));
        }
        let mut rec = self.retry_record(run_id)?;
        if matches!(
            action,
            ActionKind::DropStaging
                | ActionKind::DropOld
                | ActionKind::RollbackSwap
                | ActionKind::CompleteSwap
        ) {
            use pgwhy_core::config::EnvTag;
            let needs = |t: EnvTag| matches!(t, EnvTag::Staging | EnvTag::Production);
            let current = self
                .inner
                .real
                .as_ref()
                .and_then(|r| r.manager.entry(&rec.target.connection_id).ok())
                .map(|e| e.env_tag);
            let tag = match current {
                Some(c) if needs(c) => c,
                _ => rec.target.env_tag,
            };
            if needs(tag) {
                let ctx = crate::destructive::DestructiveContext::new(
                    rec.target.server_key.clone(),
                    rec.target.connection_name.clone(),
                    &rec.target.database,
                    tag,
                    format!("{action:?} for workflow \"{}\"", rec.workflow_name),
                );
                crate::destructive::require_typed_name(&ctx, typed_name.unwrap_or(""))?;
            }
        }
        let _guard = self.inner.locks.try_acquire(
            &rec.target.server_key,
            format!("cleanup of run {}", rec.run_id),
        )?;
        let maint: Arc<dyn MaintenanceOps> = Arc::from(
            self.inner
                .ops
                .maintenance(&rec.target.connection_id)
                .await?,
        );
        let inv = scan_inventory(&*self.inner.ops, &rec, Some(&*maint), false).await;
        let offers = retry::derive_actions(&rec, Some(&inv));
        let offer = offers
            .iter()
            .find(|a| a.kind == action)
            .cloned()
            .ok_or_else(|| {
                AppError::new(
                    ErrorKind::Refused,
                    "that action is not available for this run in its current state",
                )
            })?;
        if !offer.enabled {
            return Err(AppError::new(
                ErrorKind::Refused,
                offer
                    .disabled_reason
                    .unwrap_or_else(|| "that action is not available right now".into()),
            ));
        }
        let timeout = self.inner.config.session_drain_timeout;
        let ops = self.inner.ops.clone();
        let result = match action {
            ActionKind::KeepStaging => {
                rec.staging_kept = true;
                Ok(())
            }
            ActionKind::DropStaging => {
                let db = offer.database.clone().unwrap_or_default();
                crate::swap::drop_marked(&*maint, &db, &rec.run_id, None, timeout)
                    .await
                    .map(|_| {
                        rec.work_db_state = WorkDbState::Dropped;
                        if rec.status == RunStatus::PausedForInspection {
                            rec.status = RunStatus::Cancelled;
                            rec.warnings
                                .push(format!("staging database {db} dropped after inspection"));
                        }
                    })
            }
            ActionKind::DropOld => {
                let db = offer.database.clone().unwrap_or_default();
                crate::swap::drop_marked(&*maint, &db, &rec.run_id, Some(MarkerRole::Old), timeout)
                    .await
                    .map(|_| {
                        if rec.status == RunStatus::SucceededCleanupRequired {
                            rec.status = RunStatus::Succeeded;
                        }
                    })
            }
            ActionKind::RollbackSwap => {
                crate::swap::rollback(&*ops, &*maint, &mut rec, timeout).await
            }
            ActionKind::CompleteSwap => {
                let r = if rec.status == RunStatus::PausedForInspection {
                    crate::swap::complete_from_paused(
                        &*ops,
                        &*maint,
                        &self.inner.history,
                        &mut rec,
                        timeout,
                    )
                    .await
                } else {
                    crate::swap::complete(&*ops, &*maint, &mut rec, timeout).await
                };
                if r.is_ok() {
                    self.mark_workflow_succeeded(&rec);
                }
                r
            }
            ActionKind::Retry => unreachable!(),
        };
        if let Err(e) = &result {
            rec.warnings
                .push(format!("{} failed: {}", offer.label, e.message));
        }
        let inv = scan_inventory(
            &*self.inner.ops,
            &rec,
            Some(&*maint),
            rec.status.is_failure(),
        )
        .await;
        apply_inventory(&mut rec, inv);
        self.inner.history.save(&rec)?;
        result.map(|_| rec)
    }

    /// The actions a standalone Replace-restore record offers right now, judged against the live
    /// database list (fresh scan; nothing is persisted): complete or roll back an interrupted
    /// swap, drop what a finished or abandoned one left behind. Disabled offers carry a reason.
    /// Empty for records that are running, have no swap, or are not Replace restores.
    pub async fn operation_actions(&self, id: &RunId) -> AppResult<Vec<ActionOffer>> {
        let rec = self.inner.history.load_operation(id)?;
        let Some(r) = rec
            .restore()
            .filter(|r| r.mode == crate::history::RestoreMode::Replace)
        else {
            return Ok(Vec::new());
        };
        if lock(&self.inner.operation_cancels).contains_key(id) {
            return Ok(Vec::new());
        }
        let inv = scan_operation_inventory(&*self.inner.ops, &rec, r, None).await;
        Ok(retry::derive_operation_actions(&rec, Some(&inv)))
    }

    /// Fix a preflight finding: drop a marked leftover (marker-verified) or `ROLLBACK PREPARED`
    /// a named prepared transaction on the target. Re-run preflight afterwards.
    pub async fn apply_preflight_fix(
        &self,
        workflow: &RefreshWorkflow,
        fix: &preflight::PreflightFix,
    ) -> AppResult<()> {
        let deps = self.real()?;
        let target = deps.manager.entry(&workflow.target.connection)?;
        let _guard = self.inner.locks.try_acquire(
            &target.server_key(),
            format!("a fix for the Refresh \"{}\"", workflow.name),
        )?;
        preflight::apply_fix(
            &deps,
            &*self.inner.ops,
            workflow,
            fix,
            self.inner.config.session_drain_timeout,
        )
        .await
    }

    pub(crate) fn mark_workflow_succeeded(&self, rec: &RunRecord) {
        mark_workflow_succeeded(&self.inner, rec);
    }
}

pub(crate) fn mark_workflow_succeeded(inner: &Inner, rec: &RunRecord) {
    let Some(store) = &inner.config.workflows else {
        return;
    };
    match store.get(&rec.workflow_id) {
        Ok(mut wf) if !wf.has_succeeded => {
            wf.has_succeeded = true;
            if let Err(e) = store.save(&wf) {
                tracing::warn!(error = %e, "could not mark the workflow as having succeeded");
            }
        }
        _ => {}
    }
}

/// Drop the oldest finished records beyond the retention caps (never one that is live or still
/// offers recovery). Best effort: a failure only means the history stays larger.
fn prune_history(history: &HistoryStore) {
    if let Err(e) = history.prune(
        crate::history::KEEP_RUNS_PER_WORKFLOW,
        crate::history::KEEP_OPERATIONS,
    ) {
        tracing::warn!(error = %e, "could not prune the run history");
    }
}

fn mark_interrupted(rec: &mut RunRecord, why: &str) {
    rec.status = RunStatus::Interrupted;
    rec.finished_at = Some(now_rfc3339());
    for s in rec.steps.iter_mut() {
        if s.status == StepStatus::Running {
            s.status = StepStatus::Interrupted;
            s.finished_at = rec.finished_at.clone();
            rec.failed_step = Some(s.step);
        }
    }
    rec.error = Some(AppError::new(ErrorKind::Cancelled, why).with_class(ErrorClass::Retriable));
    rec.inventory = None;
    rec.headline = retry::headline(rec, None);
    rec.actions = retry::derive_actions(rec, None);
}

pub(crate) fn apply_inventory(rec: &mut RunRecord, inv: Inventory) {
    rec.headline = retry::headline(rec, Some(&inv));
    rec.actions = retry::derive_actions(rec, Some(&inv));
    rec.inventory = Some(inv);
}

fn presence(dbs: &[DbFact], name: &str, run: &RunId, sessions: &[SessionInfo]) -> DbPresence {
    let fact = dbs.iter().find(|d| d.name == name);
    let marker = fact
        .and_then(|f| f.comment.as_deref())
        .and_then(Marker::parse);
    DbPresence {
        name: name.to_string(),
        exists: fact.is_some(),
        owned_by_run: marker.as_ref().is_some_and(|m| m.run_id == run.0),
        marker,
        sessions: sessions.iter().filter(|s| s.database == name).count() as u32,
    }
}

/// Live re-inventory of the target server for `rec` (plus an optional source probe).
pub(crate) async fn scan_inventory(
    ops: &dyn RefreshOps,
    rec: &RunRecord,
    maint: Option<&dyn MaintenanceOps>,
    probe_source: bool,
) -> Inventory {
    let owned;
    let maint: AppResult<&dyn MaintenanceOps> = match maint {
        Some(m) if !m.is_closed() => Ok(m),
        _ => match ops.maintenance(&rec.target.connection_id).await {
            Ok(m) => {
                owned = m;
                Ok(&*owned)
            }
            Err(e) => Err(e),
        },
    };
    let target_name = rec.target.database.clone();
    let mut inv = Inventory {
        scanned_at: now_rfc3339(),
        reachable: false,
        error: None,
        target: DbPresence {
            name: target_name.clone(),
            exists: false,
            marker: None,
            owned_by_run: false,
            sessions: 0,
        },
        staging: None,
        old: None,
        sessions: Vec::new(),
        source_reachable: None,
        source_error: None,
    };
    match maint {
        Err(e) => inv.error = Some(e),
        Ok(m) => match m.databases().await {
            Err(e) => inv.error = Some(e),
            Ok(dbs) => {
                let mut names = vec![target_name.clone()];
                names.extend(rec.staging_db.clone());
                names.extend(rec.old_db.clone());
                let sessions = m.sessions(&names).await.unwrap_or_default();
                inv.reachable = true;
                inv.target = presence(&dbs, &target_name, &rec.run_id, &sessions);
                if rec.strategy == ReplaceStrategy::StagingSwap {
                    inv.staging = rec
                        .staging_db
                        .as_deref()
                        .map(|s| presence(&dbs, s, &rec.run_id, &sessions));
                    inv.old = rec
                        .old_db
                        .as_deref()
                        .map(|o| presence(&dbs, o, &rec.run_id, &sessions));
                }
                inv.sessions = sessions;
            }
        },
    }
    let is_remote = matches!(
        rec.source_mode,
        None | Some(crate::pipeline::WorkflowSource::FromRemoteDb { .. })
    );
    if probe_source && is_remote {
        match ops
            .probe(&rec.source.connection_id, &rec.source.database)
            .await
        {
            Ok(()) => inv.source_reachable = Some(true),
            Err(e) => {
                inv.source_reachable = Some(false);
                inv.source_error = Some(e);
            }
        }
    }
    inv
}

fn new_record(plan: &RunPlan) -> RunRecord {
    let strategy = plan.workflow.options.strategy;
    let is_in_place = plan.workflow.is_in_place();
    let mut source = EndpointRecord::of(&plan.source, plan.source_db());
    source.server_version = plan.source_version.clone();
    let mut target = EndpointRecord::of(&plan.target, plan.target_db());
    target.server_version = plan.target_version.clone();
    let resume = plan.resume.as_ref();
    RunRecord {
        schema_version: RECORD_SCHEMA_VERSION,
        run_id: plan.run_id.clone(),
        workflow_id: plan.workflow.id.clone(),
        workflow_name: plan.workflow.name.clone(),
        retry_of: resume.map(|r| r.retry_of.clone()),
        started_at: now_rfc3339(),
        finished_at: None,
        status: RunStatus::Running,
        strategy,
        create_mode: plan.create_mode,
        source,
        target,
        staging_db: (!is_in_place && strategy == ReplaceStrategy::StagingSwap)
            .then(|| plan.staging_db.clone()),
        old_db: (!is_in_place && strategy == ReplaceStrategy::StagingSwap && !plan.create_mode)
            .then(|| plan.old_db.clone()),
        work_db_state: match resume {
            Some(r) if r.adopt_work_db => r.work_db_state,
            _ => WorkDbState::Absent,
        },
        staging_kept: false,
        tools: ToolsRecord {
            pg_dump: plan.resolved_pg_dump().map(|t| ToolRecord {
                path: t.path.clone(),
                version: t.version.raw.clone(),
            }),
            pg_restore: plan.resolved_pg_restore().map(|t| ToolRecord {
                path: t.path.clone(),
                version: t.version.raw.clone(),
            }),
        },
        options: plan.workflow.options.clone(),
        steps: plan
            .steps()
            .into_iter()
            .map(|s| StepRecord::pending(s, strategy))
            .collect(),
        backup: plan.external_archive.as_ref().map(|(b, _)| b.clone()),
        // The text stays in the plan, which runs it; the record keeps name, mode, hash and size.
        script: plan.script.as_ref().map(ScriptRecord::redacted),
        locale: plan.locale.clone(),
        renames_completed: 0,
        swap_phase: None,
        failed_step: None,
        failed_items: Vec::new(),
        error: None,
        headline: None,
        inventory: None,
        actions: Vec::new(),
        credentials: plan.credentials,
        warnings: plan.warnings.clone(),
        confirmation_fingerprint: plan.fingerprint.clone(),
        confirmation_remembered: plan.remembered,
        source_mode: plan.workflow.source_mode.clone(),
        pause_before_swap: plan.pause_before_swap,
        dry_run: plan.dry_run,
        pipeline_steps: Vec::new(),
        transforms_hash: None,
    }
}

const STEP_TAIL: usize = 60;

/// One run in flight. Owned by its task; the swap sub-steps live in [`crate::swap`].
pub(crate) struct Runner {
    pub(crate) inner: Arc<Inner>,
    pub(crate) plan: RunPlan,
    pub(crate) rec: RunRecord,
    pub(crate) sink: EventSink,
    pub(crate) cancel: RunCancel,
    pub(crate) in_window: SwapWindow,
    maint: Option<Arc<dyn MaintenanceOps>>,
    step_started: Option<Instant>,
    step_lines: Arc<Mutex<VecDeque<String>>>,
    /// Set when the swap finished but dropping `_old` failed.
    pub(crate) cleanup_error: Option<AppError>,
}

impl Runner {
    fn new(
        inner: Arc<Inner>,
        plan: RunPlan,
        sink: EventSink,
        cancel: RunCancel,
        in_window: SwapWindow,
    ) -> Self {
        let rec = new_record(&plan);
        Self {
            inner,
            plan,
            rec,
            sink,
            cancel,
            in_window,
            maint: None,
            step_started: None,
            step_lines: Arc::default(),
            cleanup_error: None,
        }
    }

    pub(crate) fn emit(&self, ev: RunEvent) {
        (self.sink)(ev)
    }

    pub(crate) fn save(&self) -> AppResult<()> {
        self.inner.history.save(&self.rec)
    }

    pub(crate) fn save_quiet(&self) {
        if let Err(e) = self.save() {
            tracing::warn!(error = %e, run = %self.rec.run_id, "could not write the run record");
        }
    }

    pub(crate) fn run_id(&self) -> RunId {
        self.rec.run_id.clone()
    }

    pub(crate) async fn maint(&mut self) -> AppResult<Arc<dyn MaintenanceOps>> {
        if let Some(m) = self.maint.as_ref().filter(|m| !m.is_closed()) {
            return Ok(m.clone());
        }
        let m: Arc<dyn MaintenanceOps> =
            Arc::from(self.inner.ops.maintenance(&self.plan.target.id).await?);
        self.maint = Some(m.clone());
        Ok(m)
    }

    pub(crate) fn step_ctx(&self, step: StepId) -> OpCtx {
        let sink = self.sink.clone();
        let run_id = self.run_id();
        let lines = self.step_lines.clone();
        OpCtx::new(
            self.cancel.clone(),
            Arc::new(move |ev| match ev {
                OpEvent::Progress(progress) => sink(RunEvent::Progress {
                    run_id: run_id.clone(),
                    step,
                    progress,
                }),
                OpEvent::Output(line) => {
                    {
                        let mut l = lock(&lines);
                        l.push_back(line.clone());
                        while l.len() > STEP_TAIL {
                            l.pop_front();
                        }
                    }
                    sink(RunEvent::Output {
                        run_id: run_id.clone(),
                        step,
                        line,
                    });
                }
            }),
        )
    }

    fn begin_step(&mut self, step: StepId) {
        lock(&self.step_lines).clear();
        self.step_started = Some(Instant::now());
        let label = step.label(self.rec.strategy).to_string();
        if let Some(s) = self.rec.step_mut(step) {
            s.status = StepStatus::Running;
            s.started_at = Some(now_rfc3339());
        }
        self.save_quiet();
        self.emit(RunEvent::StepStarted {
            run_id: self.run_id(),
            step,
            label,
        });
    }

    fn end_step(&mut self, step: StepId, status: StepStatus, error: Option<AppError>) {
        let duration_ms = self
            .step_started
            .take()
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);
        let lines: Vec<String> = lock(&self.step_lines).iter().cloned().collect();
        if let Some(s) = self.rec.step_mut(step) {
            s.status = status;
            s.finished_at = Some(now_rfc3339());
            s.duration_ms = Some(duration_ms);
            if s.output_tail.is_empty() {
                s.output_tail = lines;
            }
            s.error = error.clone();
        }
        self.save_quiet();
        self.emit(RunEvent::StepFinished {
            run_id: self.run_id(),
            step,
            status,
            duration_ms,
            error,
        });
    }

    fn mark_step(&mut self, step: StepId, status: StepStatus, note: Option<String>) {
        if let Some(s) = self.rec.step_mut(step) {
            s.status = status;
            s.note = note;
        }
    }

    pub(crate) fn check_cancel(&self) -> AppResult<()> {
        if self.cancel.is_cancelled() {
            return Err(AppError::new(ErrorKind::Cancelled, "the run was cancelled"));
        }
        Ok(())
    }

    /// The whole state machine.
    pub(crate) async fn execute(&mut self) {
        let steps = self.plan.steps();
        let begins_at = self
            .plan
            .resume
            .as_ref()
            .map(|r| r.begins_at)
            .unwrap_or_else(|| steps.first().copied().unwrap_or(StepId::Dump));
        let begin_idx = steps.iter().position(|s| *s == begins_at).unwrap_or(0);
        self.emit(RunEvent::RunStarted {
            run_id: self.run_id(),
            record: Box::new(self.rec.clone()),
        });

        for (i, step) in steps.iter().copied().enumerate() {
            if i < begin_idx {
                self.reuse_step(step);
                continue;
            }
            if i == begin_idx {
                if let Err(e) = self.adopt_work_db().await {
                    self.begin_step(step);
                    return self.fail(step, e).await;
                }
            }
            if self.skip(step) {
                self.mark_step(step, StepStatus::Skipped, None);
                self.save_quiet();
                continue;
            }
            if step == StepId::Swap
                && self.plan.pause_before_swap
                && self.rec.strategy == ReplaceStrategy::StagingSwap
            {
                self.mark_step(
                    StepId::Swap,
                    StepStatus::Pending,
                    Some("paused before swap — inspect staging database".into()),
                );
                self.finish(RunStatus::PausedForInspection).await;
                return;
            }
            if let Err(e) = self.check_cancel() {
                self.begin_step(step);
                return self.fail(step, e).await;
            }
            self.begin_step(step);
            let res = match step {
                StepId::Dump => self.dump().await,
                StepId::DropTarget => crate::swap::drop_target(self).await,
                StepId::CreateDatabase => self.create_database().await,
                StepId::Restore => self.restore().await,
                StepId::PostRestore => self.post_restore().await,
                StepId::Verify => self.verify().await,
                StepId::Swap => self.swap().await,
            };
            match res {
                Ok(()) => self.end_step(step, StepStatus::Succeeded, None),
                Err(e) => return self.fail(step, e).await,
            }
        }
        self.succeed().await;
    }

    /// A retry that resumes against the retried run's work database takes it over: the database
    /// must still carry that run's marker (and nothing else's), and is re-stamped with this run's
    /// so every ownership check from here on (swap, "Complete the swap", drop/keep staging) sees
    /// the database as this run's. Without it the marker keeps naming the old run and the new
    /// run's own record could not act on the database it built on.
    async fn adopt_work_db(&mut self) -> AppResult<()> {
        let Some(resume) = self.plan.resume.clone().filter(|r| r.adopt_work_db) else {
            return Ok(());
        };
        let role = match self.rec.strategy {
            ReplaceStrategy::StagingSwap => MarkerRole::Staging,
            ReplaceStrategy::DropFirst => MarkerRole::WorkTarget,
        };
        let db = self.plan.work_db().to_string();
        let target = self.plan.target_db().to_string();
        let wf_id = self.plan.workflow.id.0.clone();
        let maint = self.maint().await?;
        let dbs = maint.databases().await?;
        let refuse = |why: String| AppError::new(ErrorKind::Refused, why);
        let fact = dbs
            .iter()
            .find(|d| d.name == db)
            .ok_or_else(|| refuse(format!("{db} no longer exists, so it cannot be reused")))?;
        let marker = fact
            .comment
            .as_deref()
            .and_then(Marker::parse)
            .ok_or_else(|| {
                refuse(format!(
                    "{db} is not marked by pgWhy and may be a real database, so it was not reused"
                ))
            })?;
        if marker.run_id != resume.retry_of.0
            || marker.role != role
            || marker.workflow_id != wf_id
            || marker.original_target != target
        {
            return Err(refuse(format!(
                "{db} is not the database of run {}, so it was not reused",
                resume.retry_of
            )));
        }
        let restamped = Marker::new(role, &self.rec.run_id.0, &wf_id, &target);
        maint
            .set_comment(&db, Some(&restamped.to_comment()))
            .await?;
        // The reused database was built by the retried run's transform steps.
        if let Ok(prev) = self.inner.history.load(&resume.retry_of) {
            self.rec.transforms_hash = prev.transforms_hash;
        }
        Ok(())
    }

    fn skip(&self, step: StepId) -> bool {
        match step {
            StepId::PostRestore => self.plan.script.is_none() && self.plan.pipeline.is_empty(),
            StepId::DropTarget => self.plan.create_mode,
            _ => false,
        }
    }

    fn reuse_step(&mut self, step: StepId) {
        let Some(resume) = self.plan.resume.clone() else {
            return;
        };
        let from = format!("from run {}", resume.retry_of);
        match step {
            StepId::Dump => {
                if let Some(mut b) = resume.backup.clone() {
                    b.from_run.get_or_insert(resume.retry_of.clone());
                    self.rec.backup = Some(b);
                }
                self.mark_step(
                    step,
                    StepStatus::Reused,
                    Some(format!("backup reused {from}")),
                );
            }
            StepId::DropTarget => self.mark_step(
                step,
                StepStatus::Reused,
                Some(format!("target already dropped {from}")),
            ),
            StepId::PostRestore if self.plan.script.is_none() => {
                self.mark_step(step, StepStatus::Skipped, None)
            }
            _ => self.mark_step(
                step,
                StepStatus::Reused,
                Some(format!("{} kept {from}", self.plan.work_db())),
            ),
        }
        self.save_quiet();
    }

    // ------------------------------------------------------------------ steps

    async fn dump(&mut self) -> AppResult<()> {
        let is_in_place = self.plan.workflow.is_in_place();
        let ts = staging::compact_timestamp(SystemTime::now());
        let db_name = if is_in_place {
            self.plan.target_db()
        } else {
            self.plan.source_db()
        };
        let stem = format!("{}_{}", sanitize(db_name), ts);
        let out = unique_dump_path(&self.plan.backup_dir, &stem);
        let log_dir = self.inner.history.log_dir(&self.rec.run_id)?;
        std::fs::create_dir_all(&log_dir).map_err(|e| {
            AppError::new(ErrorKind::Disk, "could not create the run's log folder")
                .with_detail(format!("{}: {e}", log_dir.display()))
        })?;
        let log = log_dir.join("dump.log");
        let ctx = self.step_ctx(StepId::Dump);
        let ops = self.inner.ops.clone();
        let res = if is_in_place {
            ops.dump_target(&self.plan, &out, &log, &ctx).await
        } else {
            ops.dump(&self.plan, &out, &log, &ctx).await
        };
        let done = match res {
            Ok(d) => d,
            Err(e) => {
                self.record_tool_error(StepId::Dump, &e);
                return Err(e);
            }
        };
        if let Some(s) = self.rec.step_mut(StepId::Dump) {
            s.exit_code = done.tool.exit_code;
            s.output_tail = done.tool.output_tail.clone();
            s.log_path = done.tool.log_path.clone();
            s.objects_done = Some(done.tool.objects_done);
        }
        if is_in_place && self.plan.resolved_pg_restore().is_none() {
            self.rec.backup = Some(BackupRecord {
                path: done.path.clone(),
                size_bytes: done.size_bytes,
                dumped_by: Some(done.dumped_by.clone()),
                reusable: true,
                reason: None,
                cause: None,
                toc_items: None,
                from_run: None,
            });
            return Ok(());
        }
        let verdict = ops.inspect_backup(&self.plan, &done.path, &ctx).await?;
        self.rec.backup = Some(BackupRecord {
            path: done.path.clone(),
            size_bytes: done.size_bytes,
            dumped_by: verdict.dumped_by.clone().or(Some(done.dumped_by.clone())),
            reusable: verdict.reusable,
            reason: verdict.reason.clone(),
            cause: verdict.cause,
            toc_items: verdict.toc_items,
            from_run: None,
        });
        if !verdict.reusable {
            return Err(AppError::new(
                ErrorKind::ToolFailed,
                format!(
                    "the new backup failed validation: {}",
                    verdict.reason.unwrap_or_default()
                ),
            )
            .with_hint("retry to take a new backup"));
        }
        Ok(())
    }

    fn record_tool_error(&mut self, step: StepId, e: &AppError) {
        let Some(data) = e.data.as_ref() else { return };
        let tail: Vec<String> = data
            .get("stderr_tail")
            .or_else(|| data.get("output_tail"))
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
            .unwrap_or_default();
        let exit = data
            .get("exit_code")
            .and_then(|v| v.as_i64())
            .map(|c| c as i32);
        let log = data
            .get("log_path")
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        if let Some(s) = self.rec.step_mut(step) {
            if !tail.is_empty() {
                s.output_tail = tail[tail.len().saturating_sub(STEP_TAIL)..].to_vec();
            }
            s.exit_code = exit.or(s.exit_code);
            s.log_path = log.or(s.log_path.clone());
        }
        if let Some(items) = data.get("failed_items") {
            if let Ok(items) = serde_json::from_value(items.clone()) {
                self.rec.failed_items = items;
            }
        }
        if let Some(steps) = data.get("pipeline_steps") {
            if let Ok(parsed) = serde_json::from_value::<Vec<PipelineStepResult>>(steps.clone()) {
                self.rec.pipeline_steps.extend(parsed);
            }
        }
    }

    async fn create_database(&mut self) -> AppResult<()> {
        let maint = self.maint().await?;
        let run_id = self.run_id();
        let wf_id = self.plan.workflow.id.0.clone();
        let target = self.plan.target_db().to_string();
        let name = self.plan.work_db().to_string();
        let timeout = self.inner.config.session_drain_timeout;
        if let Some(resume) = self.plan.resume.clone() {
            for db in &resume.drop_before_create {
                crate::swap::drop_marked(&*maint, db, &resume.retry_of, None, timeout).await?;
                self.step_ctx(StepId::CreateDatabase)
                    .output(format!("dropped {db} left by run {}", resume.retry_of));
            }
        }
        let dbs = maint.databases().await?;
        if dbs.iter().any(|d| d.name == name) {
            return Err(AppError::new(
                ErrorKind::Refused,
                format!("a database named {name} already exists on the target server"),
            )
            .with_hint(
                "it may be a real database; drop or rename it yourself if it is not needed",
            ));
        }
        maint
            .create_database(&name, self.plan.locale.as_ref())
            .await?;
        self.rec.work_db_state = WorkDbState::Created;
        let role = match self.rec.strategy {
            ReplaceStrategy::StagingSwap => MarkerRole::Staging,
            ReplaceStrategy::DropFirst => MarkerRole::WorkTarget,
        };
        let marker = Marker::new(role, &run_id.0, &wf_id, &target);
        if let Err(e) = maint.set_comment(&name, Some(&marker.to_comment())).await {
            // Created moments ago by this step: dropping it is safe even without the marker.
            let _ = maint.drop_database(&name).await;
            self.rec.work_db_state = WorkDbState::Absent;
            return Err(e);
        }
        self.step_ctx(StepId::CreateDatabase)
            .output(format!("created {name}"));
        Ok(())
    }

    async fn restore(&mut self) -> AppResult<()> {
        if self.rec.backup.is_none() {
            if let Some((b, _)) = &self.plan.external_archive {
                self.rec.backup = Some(b.clone());
            }
        }
        let backup = self
            .rec
            .backup
            .clone()
            .ok_or_else(|| AppError::internal("no backup to restore"))?;
        let db = self.plan.work_db().to_string();
        let log = self
            .inner
            .history
            .log_dir(&self.rec.run_id)?
            .join("restore.log");
        if let Some(parent) = log.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        self.rec.work_db_state = WorkDbState::Partial;
        self.save_quiet();
        let ctx = self.step_ctx(StepId::Restore);
        let ops = self.inner.ops.clone();
        let is_plain_sql = matches!(
            self.plan.external_archive,
            Some((_, pgwhy_pgtools::ArchiveKind::PlainSql))
        );
        let res = if is_plain_sql {
            ops.restore_plain_sql(&self.plan, &backup.path, &db, &log, &ctx)
                .await
        } else {
            ops.restore(&self.plan, &backup.path, &db, backup.toc_items, &log, &ctx)
                .await
        };
        match res {
            Ok(done) => {
                if let Some(s) = self.rec.step_mut(StepId::Restore) {
                    s.exit_code = done.exit_code;
                    s.output_tail = done.output_tail;
                    s.log_path = done.log_path;
                    s.objects_done = Some(done.objects_done);
                }
                self.rec.work_db_state = WorkDbState::Restored;
                Ok(())
            }
            Err(e) => {
                self.record_tool_error(StepId::Restore, &e);
                if FailureCause::from_error(&e) == Some(FailureCause::ArchiveCorrupt) {
                    if let Some(b) = self.rec.backup.as_mut() {
                        b.reusable = false;
                        b.reason = Some(e.message.clone());
                        b.cause = Some(FailureCause::ArchiveCorrupt);
                    }
                }
                Err(e)
            }
        }
    }

    /// Split `self.plan.pipeline` into `(transform_slice, trailing_verify_slice)`.
    fn split_pipeline(&self) -> (&[CompiledPipelineStep], &[CompiledPipelineStep]) {
        let p = self.plan.pipeline.as_slice();
        let trailing_start = p
            .iter()
            .rposition(|s| !matches!(s.exec, CompiledExec::Verify { .. }))
            .map(|i| i + 1)
            .unwrap_or(0);
        p.split_at(trailing_start)
    }

    async fn post_restore(&mut self) -> AppResult<()> {
        if !self.plan.pipeline.is_empty() {
            let is_in_place = self.plan.workflow.is_in_place();
            // For in-place workflows (including Dry Run), run transforms AND trailing verify steps
            // inside the same transaction so a failing assertion rolls back in-place changes cleanly
            // and Dry Run evaluates assertions against the uncommitted state before ROLLBACK.
            let steps: Vec<CompiledPipelineStep> = if is_in_place {
                self.plan.pipeline.clone()
            } else {
                self.split_pipeline().0.to_vec()
            };
            if steps.is_empty() {
                return Ok(());
            }
            self.rec.transforms_hash = self.plan.transforms_hash.clone();
            let db = self.plan.work_db().to_string();
            let ctx = self.step_ctx(StepId::PostRestore);
            let ops = self.inner.ops.clone();
            match ops
                .run_pipeline(&self.plan, &db, &steps, self.plan.dry_run, &ctx)
                .await
            {
                Ok(done) => {
                    if let Some(s) = self.rec.step_mut(StepId::PostRestore) {
                        s.objects_done = Some(done.results.len() as u64);
                        s.output_tail = done.output_tail;
                        if self.plan.dry_run {
                            s.note = Some("dry run: rolled back cleanly".into());
                        }
                    }
                    self.rec.pipeline_steps = done.results;
                    if !is_in_place {
                        self.rec.work_db_state = WorkDbState::ScriptApplied;
                    }
                    Ok(())
                }
                Err(e) => {
                    let mutated = e
                        .data
                        .as_ref()
                        .and_then(|d| d.get("any_mutated_outside_txn"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    self.record_tool_error(StepId::PostRestore, &e);
                    if !is_in_place {
                        self.rec.work_db_state = if mutated {
                            WorkDbState::Mutated
                        } else {
                            WorkDbState::Restored
                        };
                    } else if mutated {
                        // No restore sits underneath an in-place run: a no-transaction step
                        // that ran is a change the target keeps.
                        self.rec.work_db_state = WorkDbState::Mutated;
                    }
                    Err(e)
                }
            }
        } else {
            let Some(script) = self.plan.script.clone() else {
                return Ok(());
            };
            self.rec.script = Some(script.redacted());
            let db = self.plan.work_db().to_string();
            let ctx = self.step_ctx(StepId::PostRestore);
            let ops = self.inner.ops.clone();
            match ops.run_script(&self.plan, &db, &script, &ctx).await {
                Ok(done) => {
                    if let Some(s) = self.rec.step_mut(StepId::PostRestore) {
                        s.objects_done = Some(done.statements as u64);
                        s.output_tail = done.output_tail;
                    }
                    self.rec.work_db_state = WorkDbState::ScriptApplied;
                    Ok(())
                }
                Err(e) => {
                    self.record_tool_error(StepId::PostRestore, &e);
                    self.rec.work_db_state = match script.mode {
                        // Rolled back: the restore underneath is still clean.
                        ScriptMode::Transaction => WorkDbState::Restored,
                        ScriptMode::NoTransaction => WorkDbState::Mutated,
                    };
                    Err(e)
                }
            }
        }
    }

    async fn verify(&mut self) -> AppResult<()> {
        let is_in_place = self.plan.workflow.is_in_place();
        if is_in_place && !self.plan.pipeline.is_empty() {
            let verify_count = self
                .rec
                .pipeline_steps
                .iter()
                .filter(|r| r.is_verify)
                .count();
            let note = if self.plan.dry_run {
                format!("dry run: {verify_count} verification assertion(s) passed before rollback")
            } else if verify_count > 0 {
                format!("{verify_count} verification assertion(s) passed in transaction")
            } else {
                "in-place transforms committed".into()
            };
            if let Some(s) = self.rec.step_mut(StepId::Verify) {
                s.note = Some(note);
            }
            return Ok(());
        }

        let db = self.plan.work_db().to_string();
        let ctx = self.step_ctx(StepId::Verify);
        let ops = self.inner.ops.clone();
        let (_, trailing_verifies) = self.split_pipeline();
        if !trailing_verifies.is_empty() {
            let verifies = trailing_verifies.to_vec();
            match ops.run_verify_steps(&self.plan, &db, &verifies, &ctx).await {
                Ok(done) => {
                    let count = done.results.len();
                    self.rec.pipeline_steps.extend(done.results);
                    let note = format!("{count} verification assertion(s) passed");
                    if let Some(s) = self.rec.step_mut(StepId::Verify) {
                        s.note = Some(note);
                        s.output_tail = done.output_tail;
                    }
                }
                Err(e) => {
                    self.record_tool_error(StepId::Verify, &e);
                    return Err(e);
                }
            }
        } else {
            let note = ops.verify(&self.plan, &db, &ctx).await?;
            ctx.output(note.clone());
            if let Some(s) = self.rec.step_mut(StepId::Verify) {
                s.note = Some(note);
            }
        }
        if !is_in_place {
            self.rec.work_db_state = WorkDbState::Verified;
            if self.rec.strategy == ReplaceStrategy::DropFirst {
                // The restored target is now the user's database: drop pgWhy's marker.
                let maint = self.maint().await?;
                if let Err(e) = maint.set_comment(&db, None).await {
                    self.rec.warnings.push(format!(
                        "could not clear pgWhy's marker comment on {db}: {}",
                        e.message
                    ));
                }
                self.rec.work_db_state = WorkDbState::SwappedIn;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ endings

    async fn fail(&mut self, step: StepId, err: AppError) {
        let quitting = self.inner.shutting_down.load(Ordering::SeqCst);
        let cancelled = err.kind == ErrorKind::Cancelled || self.cancel.is_cancelled();
        let (step_status, status) = if cancelled && quitting {
            (StepStatus::Interrupted, RunStatus::Interrupted)
        } else if cancelled {
            (StepStatus::Cancelled, RunStatus::Cancelled)
        } else if step == StepId::Swap {
            (StepStatus::Failed, RunStatus::FailedAtSwap)
        } else {
            (StepStatus::Failed, RunStatus::FailedAtStep)
        };
        self.in_window.leave();
        self.end_step(step, step_status, Some(err.clone()));
        self.rec.failed_step = Some(step);
        self.rec.error = Some(err);
        self.finish(status).await;
    }

    async fn succeed(&mut self) {
        let status = if self.cleanup_error.is_some() {
            RunStatus::SucceededCleanupRequired
        } else {
            RunStatus::Succeeded
        };
        if let Some(e) = self.cleanup_error.clone() {
            self.rec.warnings.push(format!(
                "the swap succeeded but {} could not be dropped: {}",
                self.plan.old_db, e.message
            ));
        }
        self.finish(status).await;
        if status.is_success() && !self.plan.dry_run {
            mark_workflow_succeeded(&self.inner, &self.rec);
        }
    }

    async fn finish(&mut self, status: RunStatus) {
        self.rec.status = status;
        self.rec.finished_at = Some(now_rfc3339());
        let maint = self.maint().await.ok();
        let inv = scan_inventory(
            &*self.inner.ops,
            &self.rec,
            maint.as_deref(),
            status.is_failure(),
        )
        .await;
        apply_inventory(&mut self.rec, inv);
        self.save_quiet();
        self.apply_retention();
        self.save_quiet();
        prune_history(&self.inner.history);
        // Release server connections before announcing the end (the UI reconnects on it).
        self.maint = None;
        self.emit(RunEvent::RunFinished {
            run_id: self.run_id(),
            status,
            record: Box::new(self.rec.clone()),
        });
    }

    fn apply_retention(&mut self) {
        // Never touch user-owned external backup files.
        if matches!(
            self.plan.workflow.effective_source(),
            crate::pipeline::WorkflowSource::FromBackupFile { .. }
        ) {
            return;
        }
        let records = self
            .inner
            .history
            .list(Some(&self.rec.workflow_id))
            .unwrap_or_default();
        let mut protected = retry::protected_backups(&records);
        if let Some(b) = &self.rec.backup {
            if self.rec.status.is_failure() || self.rec.status == RunStatus::PausedForInspection {
                protected.insert(b.path.clone());
            }
        }
        let policy = pgwhy_pgtools::RetentionPolicy {
            keep_last: self.inner.config.retention_keep,
            suffixes: vec![".dump".into()],
        };
        if let Err(e) = pgwhy_pgtools::apply_retention(&self.plan.backup_dir, &policy, &protected) {
            self.rec
                .warnings
                .push(format!("backup retention: {}", e.message));
        }
    }
}

/// `<stem>.dump`, numbered when taken. Names are second-granular, so two runs of a workflow inside
/// one second would otherwise stop on "a backup already exists".
fn unique_dump_path(dir: &std::path::Path, stem: &str) -> PathBuf {
    let mut path = dir.join(format!("{stem}.dump"));
    let mut n = 1;
    while path.exists() {
        n += 1;
        path = dir.join(format!("{stem}_{n}.dump"));
    }
    path
}

/// File-name-safe rendering of a database name.
fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(60)
        .collect();
    if s.is_empty() {
        "db".into()
    } else {
        s
    }
}

/// The run lock key for a connection id via the real manager (helper for the app layer).
pub fn server_key_of(deps: &RealDeps, id: &ConnectionId) -> AppResult<ServerKey> {
    Ok(deps.manager.entry(id)?.server_key())
}

/// Live inventory of a Replace-restore's databases (target, staging, `_old`), keyed on the
/// operation's own id as marker owner.
pub(crate) async fn scan_operation_inventory(
    ops: &dyn RefreshOps,
    rec: &crate::history::OperationRecord,
    r: &crate::history::RestoreDetail,
    maint: Option<&dyn MaintenanceOps>,
) -> Inventory {
    let owned;
    let maint: AppResult<&dyn MaintenanceOps> = match maint {
        Some(m) if !m.is_closed() => Ok(m),
        _ => match ops.maintenance(&r.target.connection_id).await {
            Ok(m) => {
                owned = m;
                Ok(&*owned)
            }
            Err(e) => Err(e),
        },
    };
    let target_name = r.target.database.clone();
    let swap = r.swap.as_ref();
    let staging = swap.and_then(|s| s.staging_db.clone());
    let old = swap.and_then(|s| s.old_db.clone());
    let mut inv = Inventory {
        scanned_at: now_rfc3339(),
        reachable: false,
        error: None,
        target: DbPresence {
            name: target_name.clone(),
            exists: false,
            marker: None,
            owned_by_run: false,
            sessions: 0,
        },
        staging: None,
        old: None,
        sessions: Vec::new(),
        source_reachable: None,
        source_error: None,
    };
    match maint {
        Err(e) => inv.error = Some(e),
        Ok(m) => match m.databases().await {
            Err(e) => inv.error = Some(e),
            Ok(dbs) => {
                let mut names = vec![target_name.clone()];
                names.extend(staging.clone());
                names.extend(old.clone());
                let sessions = m.sessions(&names).await.unwrap_or_default();
                inv.reachable = true;
                inv.target = presence(&dbs, &target_name, &rec.id, &sessions);
                inv.staging = staging.map(|s| presence(&dbs, &s, &rec.id, &sessions));
                inv.old = old.map(|o| presence(&dbs, &o, &rec.id, &sessions));
                inv.sessions = sessions;
            }
        },
    }
    inv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dump_names_are_numbered_when_taken() {
        let dir = tempfile::tempdir().unwrap();
        let name = || unique_dump_path(dir.path(), "shop_20261105_120000");
        assert_eq!(name(), dir.path().join("shop_20261105_120000.dump"));
        std::fs::write(name(), "").unwrap();
        assert_eq!(name(), dir.path().join("shop_20261105_120000_2.dump"));
        std::fs::write(name(), "").unwrap();
        assert_eq!(name(), dir.path().join("shop_20261105_120000_3.dump"));
    }
}
