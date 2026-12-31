//! Background sync engine for GitLab data synchronization.
//!
//! This module provides the core sync functionality:
//! - Scheduled background sync at configurable intervals
//! - MR fetching with scope filters (author/reviewer)
//! - Diff and comment fetching during sync
//! - Sync queue processing (pushing local actions to GitLab)
//! - Sync logging for status display
//! - MR purge on merge/close per FR-005a

use crate::db::auto_merge;
use crate::db::auto_run;
use crate::db::pool::DbPool;
use crate::error::AppError;
use crate::models::project::{self, Project};
use crate::models::sync_action::ActionType;
use crate::services::gitlab_client::{
    BatchedMrState, GitLabClient, GitLabClientConfig, GitLabDiffVersion, GitLabDiscussion,
    GitLabMergeRequest, MergeRequestsQuery,
};
use crate::services::sync_events::{
    ActionSyncedPayload, AuthExpiredPayload, AutoMergeUpdatedPayload, AutoRunNotificationPayload,
    AutoRunUpdatedPayload, EventEmitter, IssuesUpdatedPayload, MrReadyPayload, MrUpdateType,
    MrUpdatedPayload, PipelineStatusChangedPayload, SyncPhase, SyncProgressPayload,
    ACTION_SYNCED_EVENT, AUTH_EXPIRED_EVENT, AUTO_MERGE_UPDATED_EVENT, AUTO_RUN_NOTIFICATION_EVENT,
    AUTO_RUN_UPDATED_EVENT, ISSUES_UPDATED_EVENT, MR_READY_EVENT, MR_UPDATED_EVENT,
    PIPELINE_STATUS_CHANGED_EVENT, SYNC_PROGRESS_EVENT,
};
use crate::services::sync_processor;
use crate::services::sync_queue;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, RwLock};
use tokio::time;

/// Sync interval while an app window has focus. Not user-configurable: every
/// running app polls the shared GitLab server, and freshness on opening the
/// app comes from the focus catch-up sync rather than a short interval.
pub const DEFAULT_SYNC_INTERVAL_SECS: u64 = 300;

/// While no app window has focus during office hours, periodic syncs run at
/// most this often (or at the configured interval if that is longer).
/// Focusing the app catches up immediately when the last sync is older than
/// the configured interval.
pub const BACKGROUND_SYNC_INTERVAL_SECS: u64 = 600;

/// Background cadence outside office hours (evenings, nights, weekends):
/// rarely anyone looking, but the cache should not go hours stale either.
pub const OFF_HOURS_SYNC_INTERVAL_SECS: u64 = 2400;

/// Office hours in local time, Monday to Friday: `[start, end)` hours.
const OFFICE_HOURS: std::ops::Range<u32> = 8..18;

/// How often the sync loop checks whether a periodic sync is due. The check
/// is a clock comparison, so it is cheap; it keeps the real cadence close to
/// the target even when macOS delays timers (sleep, App Nap).
const SYNC_CHECK_SECS: u64 = 60;

/// First retry after a sync that failed (e.g. the network was not back yet
/// right after waking). Doubles per consecutive failure, capped at the
/// regular cadence.
const FAILED_SYNC_RETRY_SECS: u64 = 120;

/// A manual (non-force) sync is skipped when the last sync of any kind
/// completed cleanly less than this long ago: mashing refresh, or several UI
/// entry points firing at once, would otherwise re-fetch everything each time.
/// Force syncs (used after config changes) bypass this.
pub const MANUAL_SYNC_COOLDOWN_SECS: u64 = 30;

/// How often MRs marked "merge when ready" are checked, focused or not and
/// at any hour: the user asked for this merge, so it should land soon after
/// the last approval or green pipeline. Runs separately from the full sync
/// and is light: per claimed MR, one MR detail and one approvals request
/// (plus a rebase or merge when due). Nothing hits the network without a
/// claim.
const AUTO_MERGE_CHECK_SECS: u64 = 30;

/// Default interval for refreshing the issue cache (30 minutes).
/// Issues change less often than MRs, so we don't need to hit the API
/// every MR sync tick.
pub const DEFAULT_ISSUE_SYNC_INTERVAL_SECS: u64 = 1800;

/// Maximum number of log entries to keep.
const MAX_LOG_ENTRIES: i64 = 50;

/// Cache size warning threshold in bytes (400MB - warn before hitting 500MB limit).
const CACHE_SIZE_WARNING_BYTES: i64 = 400 * 1024 * 1024;

/// Cache size hard limit in bytes (500MB per spec).
const CACHE_SIZE_LIMIT_BYTES: i64 = 500 * 1024 * 1024;

/// Maximum number of MRs to sync concurrently within an instance.
const MAX_CONCURRENT_MRS: usize = 4;

/// Get the current Unix timestamp.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Sync engine configuration. Fixed at the defaults in the app (the sync
/// settings were removed); tests and benchmarks may construct their own.
#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// Sync interval in seconds.
    pub interval_secs: u64,

    /// Maximum number of MRs to sync per interval.
    pub max_mrs_per_sync: usize,

    /// How often to refresh cached issues, in seconds. Issues change more
    /// slowly than MRs so this is typically a multiple of `interval_secs`.
    pub issue_interval_secs: u64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            interval_secs: DEFAULT_SYNC_INTERVAL_SECS,
            max_mrs_per_sync: 100,
            issue_interval_secs: DEFAULT_ISSUE_SYNC_INTERVAL_SECS,
        }
    }
}

/// Periodic ticker whose first tick is one `period` from now. Missed ticks
/// (a sync that ran longer than the interval) are delayed rather than fired
/// back-to-back, so a slow GitLab server never causes continuous syncing.
fn sync_ticker(period: Duration) -> time::Interval {
    let mut ticker = time::interval_at(time::Instant::now() + period, period);
    ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    ticker
}

/// Status of the sync engine.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncStatus {
    /// Whether sync is currently running.
    pub is_syncing: bool,

    /// Last successful sync timestamp.
    pub last_sync_time: Option<i64>,

    /// Last sync error message.
    pub last_error: Option<String>,

    /// Count of pending sync actions.
    pub pending_actions: i64,

    /// Count of failed sync actions.
    pub failed_actions: i64,

    /// Number of MRs synced in last run.
    pub last_sync_mr_count: i64,

    /// Current cache size in bytes.
    pub cache_size_bytes: i64,

    /// Whether the cache is approaching the size limit.
    pub cache_size_warning: bool,
}

/// Sync log entry matching the sync_log table.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct SyncLogEntry {
    pub id: i64,
    pub operation: String,
    pub status: String,
    pub mr_id: Option<i64>,
    pub message: Option<String>,
    pub duration_ms: Option<i64>,
    pub timestamp: i64,
}

/// MRs fetched from GitLab for one instance, plus whether the fetch was complete.
///
/// `complete` is false when any scope fetch failed or the result was truncated.
/// Callers must not soft-purge (mark missing MRs as merged) on an incomplete fetch.
struct FetchedMrs {
    mrs: Vec<GitLabMergeRequest>,
    complete: bool,
}

/// Result of a sync operation.
#[derive(Debug, Default)]
pub struct SyncResult {
    /// Number of MRs fetched/updated.
    pub mr_count: i64,

    /// Number of MRs purged (merged/closed).
    pub purged_count: i64,

    /// Number of actions pushed to GitLab.
    pub actions_pushed: i64,

    /// Number of errors encountered.
    pub errors: Vec<String>,

    /// Duration of the sync in milliseconds.
    pub duration_ms: i64,

    /// Number of API calls made during this sync.
    pub api_calls: u64,
}

/// Commands that can be sent to the sync engine.
#[derive(Debug)]
pub enum SyncCommand {
    /// Trigger an immediate sync. If `force` is true, skip the
    /// "MR unchanged" optimisation so diffs/files are always re-fetched.
    TriggerSync { force: bool },

    /// Flush pending actions of the given types immediately.
    FlushActions(Vec<ActionType>),

    /// Run the auto-merge processor immediately, without doing a full MR sync.
    ProcessAutoMerge,

    /// Run the auto-run (manual job) processor immediately.
    ProcessAutoRun,

    /// An app window gained focus: sync now if the last sync is older than
    /// the configured interval (periodic syncs are throttled in the background).
    AppFocused,

    /// Stop the sync engine.
    Stop,
}

/// Manual sync requests waiting for the sync loop, coalesced into one.
///
/// At most one `TriggerSync` command sits in the channel at a time: the first
/// request enqueues it, later ones only merge into this state (a force
/// request upgrades a pending non-force one). The loop takes the state when
/// it handles the command, so a request arriving while that sync runs
/// enqueues exactly one follow-up.
#[derive(Default)]
struct PendingManualSync(AtomicU8);

impl PendingManualSync {
    const NONE: u8 = 0;
    const NORMAL: u8 = 1;
    const FORCE: u8 = 2;

    /// Record a request. Returns true if the caller must enqueue the
    /// `TriggerSync` command (nothing was pending yet).
    fn request(&self, force: bool) -> bool {
        let level = if force { Self::FORCE } else { Self::NORMAL };
        self.0.fetch_max(level, Ordering::AcqRel) == Self::NONE
    }

    /// Take the pending request: `Some(force)`, or `None` if nothing was pending.
    fn take(&self) -> Option<bool> {
        match self.0.swap(Self::NONE, Ordering::AcqRel) {
            Self::NONE => None,
            level => Some(level == Self::FORCE),
        }
    }
}

/// What the sync loop does with a (coalesced) manual sync request.
#[derive(Debug, PartialEq, Eq)]
enum ManualSyncDecision {
    /// Run a full sync.
    Run { force: bool },
    /// Skip: the last clean sync is younger than `MANUAL_SYNC_COOLDOWN_SECS`.
    /// Carries how long ago it completed.
    Cooldown(Duration),
}

/// Decide whether a manual sync runs. `since_clean_sync` is the time since
/// the last sync that completed without errors (`None` if the last sync
/// failed or none ran yet), so a retry after a failure is never throttled.
fn manual_sync_decision(force: bool, since_clean_sync: Option<Duration>) -> ManualSyncDecision {
    match since_clean_sync {
        Some(elapsed) if !force && elapsed < Duration::from_secs(MANUAL_SYNC_COOLDOWN_SECS) => {
            ManualSyncDecision::Cooldown(elapsed)
        }
        _ => ManualSyncDecision::Run { force },
    }
}

/// Whether a sync run completed without errors (feeds the manual cooldown).
fn sync_was_clean(result: &Result<SyncResult, AppError>) -> bool {
    matches!(result, Ok(r) if r.errors.is_empty())
}

/// Wall-clock time since `t`. Sync freshness must use the wall clock: on
/// macOS `Instant` (and tokio timers) stop while the machine sleeps, so after
/// a night with the lid closed an `Instant` says the last sync was minutes
/// ago. A clock set backwards reads as "long ago", so the next check syncs.
fn wall_elapsed(t: SystemTime) -> Duration {
    SystemTime::now().duration_since(t).unwrap_or(Duration::MAX)
}

/// Monday to Friday, inside `OFFICE_HOURS` (local time).
fn is_office_hours(local: chrono::NaiveDateTime) -> bool {
    use chrono::{Datelike, Timelike, Weekday};
    !matches!(local.weekday(), Weekday::Sat | Weekday::Sun) && OFFICE_HOURS.contains(&local.hour())
}

/// How old the last sync attempt may get before the loop syncs again.
///
/// Focused: the configured interval. In the background: at least
/// `BACKGROUND_SYNC_INTERVAL_SECS` during office hours and
/// `OFF_HOURS_SYNC_INTERVAL_SECS` outside them. After `failures` consecutive
/// failed attempts it retries sooner (2, 4, 8… minutes), never later than
/// the regular cadence.
fn periodic_sync_period(
    focused: bool,
    interval_secs: u64,
    local: chrono::NaiveDateTime,
    failures: u32,
) -> Duration {
    let regular = if focused {
        interval_secs
    } else if is_office_hours(local) {
        interval_secs.max(BACKGROUND_SYNC_INTERVAL_SECS)
    } else {
        interval_secs.max(OFF_HOURS_SYNC_INTERVAL_SECS)
    };
    let secs = match failures {
        0 => regular,
        n => FAILED_SYNC_RETRY_SECS
            .saturating_mul(1 << (n - 1).min(16))
            .min(regular),
    };
    Duration::from_secs(secs)
}

/// When the sync loop last ran a full sync, by the wall clock.
struct SyncClock {
    /// Completion of the last sync attempt, clean or not.
    last_attempt: SystemTime,
    /// Completion of the last attempt, if it was clean (feeds the manual
    /// cooldown, so a retry after a failure is never throttled).
    last_clean: Option<SystemTime>,
    /// Failed attempts in a row (speeds up the next retry).
    failures: u32,
}

impl SyncClock {
    fn after(result: &Result<SyncResult, AppError>) -> Self {
        let mut clock = Self {
            last_attempt: UNIX_EPOCH,
            last_clean: None,
            failures: 0,
        };
        clock.record(result);
        clock
    }

    fn record(&mut self, result: &Result<SyncResult, AppError>) {
        self.last_attempt = SystemTime::now();
        if sync_was_clean(result) {
            self.last_clean = Some(self.last_attempt);
            self.failures = 0;
        } else {
            self.last_clean = None;
            self.failures = self.failures.saturating_add(1);
        }
    }

    fn since_attempt(&self) -> Duration {
        wall_elapsed(self.last_attempt)
    }

    fn since_clean(&self) -> Option<Duration> {
        self.last_clean.map(wall_elapsed)
    }

    /// Whether a periodic sync is due now.
    fn due(&self, focused: bool, interval_secs: u64) -> bool {
        let local = chrono::Local::now().naive_local();
        self.since_attempt() >= periodic_sync_period(focused, interval_secs, local, self.failures)
    }
}

/// Lightweight handle for controlling the background sync engine.
///
/// Managed as Tauri state. Communicates with the background sync loop
/// via an mpsc channel, avoiding lock contention.
#[derive(Clone)]
pub struct SyncHandle {
    /// Command channel sender.
    command_tx: mpsc::Sender<SyncCommand>,

    /// Whether any app window has focus. Periodic syncs slow down to the
    /// background cadence (see `periodic_sync_period`) while this is false.
    app_focused: Arc<AtomicBool>,

    /// Coalesced manual sync requests (see `PendingManualSync`).
    pending_manual: Arc<PendingManualSync>,
}

impl SyncHandle {
    /// Record an app window focus change (called from the Tauri window-event
    /// callback, so it must not block). Regaining focus asks the engine to
    /// catch up if the background throttle left the data stale.
    pub fn set_app_focused(&self, focused: bool) {
        let was_focused = self.app_focused.swap(focused, Ordering::Relaxed);
        if focused && !was_focused {
            // Best effort: if the channel is full a sync is already queued.
            let _ = self.command_tx.try_send(SyncCommand::AppFocused);
        }
    }

    /// Trigger an immediate sync.
    /// When `force` is true the "MR unchanged" optimisation is bypassed
    /// so diffs and files are always re-fetched.
    ///
    /// Requests are coalesced: while one is queued, further requests merge
    /// into it. A non-force request is answered without network I/O when the
    /// last clean sync is younger than `MANUAL_SYNC_COOLDOWN_SECS`. Either
    /// way exactly one `sync-progress` complete/failed event follows.
    pub async fn trigger_sync_force(&self, force: bool) -> Result<(), AppError> {
        if !self.pending_manual.request(force) {
            return Ok(());
        }
        let sent = self
            .command_tx
            .send(SyncCommand::TriggerSync { force })
            .await;
        if sent.is_err() {
            self.pending_manual.take();
            return Err(AppError::internal("Sync engine not running"));
        }
        Ok(())
    }

    /// Trigger an immediate (non-force) sync.
    pub async fn trigger_sync(&self) -> Result<(), AppError> {
        self.trigger_sync_force(false).await
    }

    /// Flush pending actions of the given types immediately.
    pub async fn flush_actions(&self, types: Vec<ActionType>) -> Result<(), AppError> {
        self.command_tx
            .send(SyncCommand::FlushActions(types))
            .await
            .map_err(|_| AppError::internal("Sync engine not running"))
    }

    /// Flush only pending approval actions immediately.
    pub async fn flush_approvals(&self) -> Result<(), AppError> {
        self.flush_actions(vec![ActionType::Approve]).await
    }

    /// Process the auto-merge queue immediately. Useful right after the user
    /// claims an MR so they don't wait for the next periodic sync tick.
    pub async fn process_auto_merge_now(&self) -> Result<(), AppError> {
        self.command_tx
            .send(SyncCommand::ProcessAutoMerge)
            .await
            .map_err(|_| AppError::internal("Sync engine not running"))
    }

    /// Process auto-run claims immediately. Useful right after the user arms
    /// a job so an already-ready pipeline is played without waiting a tick.
    pub async fn process_auto_run_now(&self) -> Result<(), AppError> {
        self.command_tx
            .send(SyncCommand::ProcessAutoRun)
            .await
            .map_err(|_| AppError::internal("Sync engine not running"))
    }

    /// Flush pending comment-related actions (comment, reply, resolve, unresolve, delete, edit) immediately.
    pub async fn flush_comments(&self) -> Result<(), AppError> {
        self.flush_actions(vec![
            ActionType::Comment,
            ActionType::Reply,
            ActionType::Resolve,
            ActionType::Unresolve,
            ActionType::DeleteComment,
            ActionType::EditComment,
        ])
        .await
    }
}

/// Background sync engine.
///
/// Manages periodic synchronization with GitLab, including:
/// - Fetching new/updated MRs
/// - Fetching diffs and comments
/// - Pushing local actions to GitLab
/// - Purging merged/closed MRs
#[derive(Clone)]
pub struct SyncEngine {
    /// Database connection pool.
    pool: DbPool,

    /// Current configuration.
    config: Arc<RwLock<SyncConfig>>,

    /// Sync status.
    status: Arc<RwLock<SyncStatus>>,

    /// Event emitter for notifying the frontend (or no-op for benchmarks).
    emitter: Arc<dyn EventEmitter>,

    /// MR IDs already notified as ready-to-merge this session (avoids duplicate notifications).
    notified_mr_ready: Arc<RwLock<HashSet<i64>>>,

    /// Previous pipeline statuses for pinned projects, keyed by (instance_id, project_id).
    /// Used to detect status transitions and emit notifications.
    previous_pipeline_statuses: Arc<RwLock<HashMap<(i64, i64), String>>>,

    /// Last time the issue cache was refreshed, keyed by instance id.
    /// Empty key means "never synced this session" so the next run will fetch.
    last_issue_sync: Arc<RwLock<HashMap<i64, SystemTime>>>,

    /// Authenticated user per instance, keyed by instance id and the token it
    /// was validated with. Avoids a validate_token API call on every sync tick;
    /// invalidated automatically when the stored token changes (re-auth).
    cached_instance_users: Arc<RwLock<HashMap<i64, CachedInstanceUser>>>,
}

/// Cached result of validate_token for one instance.
#[derive(Debug, Clone)]
struct CachedInstanceUser {
    /// Token the user was validated with (cache is stale if it changes).
    token: String,
    user_id: i64,
    username: String,
}

impl SyncEngine {
    /// Create a new sync engine.
    pub fn new(pool: DbPool, emitter: Arc<dyn EventEmitter>) -> Self {
        Self {
            pool,
            config: Arc::new(RwLock::new(SyncConfig::default())),
            status: Arc::new(RwLock::new(SyncStatus::default())),
            emitter,
            notified_mr_ready: Arc::new(RwLock::new(HashSet::new())),
            previous_pipeline_statuses: Arc::new(RwLock::new(HashMap::new())),
            last_issue_sync: Arc::new(RwLock::new(HashMap::new())),
            cached_instance_users: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Update the sync configuration.
    pub async fn set_config(&self, config: SyncConfig) {
        *self.config.write().await = config;
    }

    /// Emit an event with a serializable payload. Errors are silently logged.
    fn emit_event<T: Serialize>(&self, event: &str, payload: &T) {
        self.emitter.emit_json(
            event,
            serde_json::to_value(payload).unwrap_or_default(),
        );
    }

    /// Emit a sync-progress event to the frontend.
    fn emit_progress(&self, phase: SyncPhase, message: impl Into<String>) {
        self.emit_event(
            SYNC_PROGRESS_EVENT,
            &SyncProgressPayload {
                phase,
                message: message.into(),
                processed: None,
                total: None,
                is_error: false,
            },
        );
    }

    /// Answer a manual sync skipped by the cooldown. Frontends wait for a
    /// complete/failed `sync-progress` event, so emit the completion a real
    /// sync would, without counts: nothing was fetched.
    fn emit_sync_skipped(&self, since: Duration) {
        self.emit_event(
            SYNC_PROGRESS_EVENT,
            &SyncProgressPayload {
                phase: SyncPhase::Complete,
                message: format!(
                    "Sync skipped: last sync completed {}s ago",
                    since.as_secs()
                ),
                processed: None,
                total: None,
                is_error: false,
            },
        );
    }

    /// Emit an mr-updated event to the frontend.
    fn emit_mr_updated(&self, mr_id: i64, instance_id: i64, iid: i64, update_type: MrUpdateType) {
        self.emit_event(
            MR_UPDATED_EVENT,
            &MrUpdatedPayload {
                mr_id,
                update_type,
                instance_id,
                iid,
            },
        );
    }

    /// Start the background sync loop.
    ///
    /// Spawns a background task that owns the engine and runs sync at the
    /// configured interval. Returns a lightweight `SyncHandle` for sending
    /// commands (trigger, flush, stop) without holding a lock.
    pub fn start_background(
        pool: DbPool,
        config: SyncConfig,
        emitter: Arc<dyn EventEmitter>,
    ) -> SyncHandle {
        let (tx, mut rx) = mpsc::channel::<SyncCommand>(16);
        let config_for_task = Arc::new(RwLock::new(config));
        // Assume focused until the window system says otherwise (iOS never
        // reports focus changes, so it keeps the configured interval).
        let app_focused = Arc::new(AtomicBool::new(true));
        let focused_for_task = app_focused.clone();
        let pending_manual = Arc::new(PendingManualSync::default());
        let pending_for_task = pending_manual.clone();

        tokio::spawn(async move {
            // Brief delay so the app window appears before we start network I/O
            tokio::time::sleep(Duration::from_secs(3)).await;

            let engine = SyncEngine {
                pool,
                config: config_for_task,
                status: Arc::new(RwLock::new(SyncStatus::default())),
                emitter,
                notified_mr_ready: Arc::new(RwLock::new(HashSet::new())),
                previous_pipeline_statuses: Arc::new(RwLock::new(HashMap::new())),
                last_issue_sync: Arc::new(RwLock::new(HashMap::new())),
                cached_instance_users: Arc::new(RwLock::new(HashMap::new())),
            };

            // Recover any actions stuck in 'syncing' state from a previous crash
            if let Err(e) = sync_queue::recover_stale_syncing_actions(&engine.pool).await {
                eprintln!("[sync] Failed to recover stale syncing actions: {}", e);
            }

            // Run initial sync immediately
            eprintln!("[sync] Running initial background sync...");
            let initial = engine.run_sync().await;
            let mut clock = SyncClock::after(&initial);
            match initial {
                Ok(r) => {
                    eprintln!(
                        "[sync] Initial sync complete: {} MRs, {} purged, {} errors",
                        r.mr_count,
                        r.purged_count,
                        r.errors.len()
                    );
                    for err in &r.errors {
                        eprintln!("[sync] Error: {}", err);
                    }
                }
                Err(e) => eprintln!("[sync] Initial sync error: {}", e),
            }

            // Periodic syncs are driven by wall-clock age checks rather than a
            // ticker of the sync interval: tokio timers pause while macOS
            // sleeps, so a 5-minute ticker can leave data hours old after a
            // night with the lid closed. Checking every minute also syncs
            // promptly after waking.
            let mut check = sync_ticker(Duration::from_secs(SYNC_CHECK_SECS));

            // Fast ticker for auto-run claims: a deploy shouldn't wait up to
            // 5 minutes after the build finishes. Each tick is a cheap local
            // COUNT(*) and only hits the network while a claim exists.
            let mut auto_run_interval = sync_ticker(Duration::from_secs(30));

            // Fast lane for "merge when ready" claims, separate from the
            // full sync (see AUTO_MERGE_CHECK_SECS).
            let mut auto_merge_interval =
                sync_ticker(Duration::from_secs(AUTO_MERGE_CHECK_SECS));

            loop {
                tokio::select! {
                    _ = check.tick() => {
                        // Throttled while the app is in the background (more
                        // so outside office hours): nobody is looking, so a
                        // slower cadence keeps notifications and the offline
                        // cache fresh without polling GitLab 24/7.
                        let interval_secs = { engine.config.read().await.interval_secs };
                        let focused = focused_for_task.load(Ordering::Relaxed);
                        if !clock.due(focused, interval_secs) {
                            continue;
                        }
                        eprintln!(
                            "[sync] Running periodic sync ({}, last attempt {}s ago)...",
                            if focused { "focused" } else { "background" },
                            clock.since_attempt().as_secs()
                        );
                        let result = engine.run_sync().await;
                        if let Err(e) = &result {
                            eprintln!("[sync] Periodic sync error: {}", e);
                        }
                        clock.record(&result);
                    }
                    _ = auto_merge_interval.tick() => {
                        if let Ok(true) = auto_merge::has_active_claims(&engine.pool).await {
                            engine.process_auto_merge_claims().await;
                        }
                    }
                    _ = auto_run_interval.tick() => {
                        if let Ok(true) = crate::db::auto_run::has_active_claims(&engine.pool).await {
                            engine.process_auto_run_claims().await;
                        }
                    }
                    Some(cmd) = rx.recv() => {
                        match cmd {
                            SyncCommand::TriggerSync { force } => {
                                // Requests that arrived while this one was
                                // queued are merged into the pending state.
                                let force = pending_for_task.take().unwrap_or(false) || force;
                                match manual_sync_decision(force, clock.since_clean()) {
                                    ManualSyncDecision::Cooldown(since) => {
                                        eprintln!(
                                            "[sync] Manual sync skipped: last sync {}s ago",
                                            since.as_secs()
                                        );
                                        engine.emit_sync_skipped(since);
                                    }
                                    ManualSyncDecision::Run { force } => {
                                        eprintln!("[sync] Manual sync triggered (force={})", force);
                                        let result = engine.run_sync_with_force(force).await;
                                        if let Err(e) = &result {
                                            eprintln!("[sync] Manual sync error: {}", e);
                                        }
                                        clock.record(&result);
                                    }
                                }
                            }
                            SyncCommand::AppFocused => {
                                let interval_secs = { engine.config.read().await.interval_secs };
                                if clock.due(true, interval_secs) {
                                    eprintln!(
                                        "[sync] App focused with stale data (last attempt {}s ago), syncing now",
                                        clock.since_attempt().as_secs()
                                    );
                                    let result = engine.run_sync().await;
                                    if let Err(e) = &result {
                                        eprintln!("[sync] Focus sync error: {}", e);
                                    }
                                    clock.record(&result);
                                }
                            }
                            SyncCommand::FlushActions(action_types) => {
                                eprintln!("[sync] Flushing {:?} actions immediately", action_types);
                                if let Err(e) = engine.flush_actions_by_types(&action_types).await {
                                    eprintln!("[sync] Flush actions error: {}", e);
                                }
                            }
                            SyncCommand::ProcessAutoMerge => {
                                eprintln!("[sync] Processing auto-merge claims (on-demand)");
                                engine.process_auto_merge_claims().await;
                            }
                            SyncCommand::ProcessAutoRun => {
                                eprintln!("[sync] Processing auto-run claims (on-demand)");
                                engine.process_auto_run_claims().await;
                            }
                            SyncCommand::Stop => {
                                eprintln!("[sync] Sync engine stopping");
                                break;
                            }
                        }
                    }
                }
            }
            eprintln!("[sync] Sync engine stopped");
        });

        SyncHandle {
            command_tx: tx,
            app_focused,
            pending_manual,
        }
    }

    /// Run a single sync operation.
    ///
    /// This is the main sync logic that:
    /// 1. Fetches MRs from all configured GitLab instances
    /// 2. Fetches diffs and comments for each MR
    /// 3. Pushes pending local actions to GitLab
    /// 4. Purges merged/closed MRs
    pub async fn run_sync(&self) -> Result<SyncResult, AppError> {
        self.run_sync_with_force(false).await
    }

    pub async fn run_sync_with_force(&self, force: bool) -> Result<SyncResult, AppError> {
        let start = Instant::now();
        let sync_run_id = uuid::Uuid::new_v4().to_string();

        // Emit starting event
        self.emit_progress(SyncPhase::Starting, "Starting sync...");

        // Mark sync as in progress
        {
            let mut status = self.status.write().await;
            status.is_syncing = true;
        }

        let mut result = SyncResult {
            mr_count: 0,
            purged_count: 0,
            actions_pushed: 0,
            errors: Vec::new(),
            duration_ms: 0,
            api_calls: 0,
        };

        // Get all GitLab instances
        let instances = self.get_gitlab_instances().await?;
        eprintln!("[sync] Found {} GitLab instance(s)", instances.len());

        for instance in &instances {
            eprintln!(
                "[sync] Syncing instance: {} (id={})",
                instance.url, instance.id
            );
        }

        // Track total API calls across all instances
        let mut total_api_calls: u64 = 0;

        // Sync all instances concurrently — they're independent of each other.
        // The sync-queue action push deliberately happens once afterwards, not
        // per instance (see below).
        let run_id: &str = &sync_run_id;
        let instance_results = futures::future::join_all(instances.iter().map(
            |instance| async move { (instance, self.sync_instance(instance, run_id, force).await) },
        ))
        .await;

        for (instance, instance_result) in instance_results {
            match instance_result {
                Ok(instance_result) => {
                    result.mr_count += instance_result.mr_count;
                    result.purged_count += instance_result.purged_count;
                    result.actions_pushed += instance_result.actions_pushed;
                    result.errors.extend(instance_result.errors);
                    total_api_calls += instance_result.api_calls;
                }
                Err(e) => {
                    // Emit auth-expired event if this is an authentication error
                    if e.is_authentication_expired() {
                        self.emit_event(
                            AUTH_EXPIRED_EVENT,
                            &AuthExpiredPayload {
                                instance_id: e.get_expired_instance_id().unwrap_or(instance.id),
                                instance_url: e
                                    .get_expired_instance_url()
                                    .unwrap_or(&instance.url)
                                    .to_string(),
                                message: format!(
                                    "Authentication expired for {}. Please re-authenticate.",
                                    instance.url
                                ),
                            },
                        );
                    }
                    result
                        .errors
                        .push(format!("Instance {}: {}", instance.url, e));
                }
            }
        }

        // Push pending local actions once for the whole run, resolving the
        // right client per action. This used to live inside sync_instance,
        // but the queue isn't scoped per instance: every instance pass pushed
        // ALL pending actions with its own client (wrong instance for some),
        // and with instances now syncing concurrently that would also race.
        self.emit_progress(SyncPhase::PushingActions, "Processing sync queue");
        match sync_queue::get_pending_actions(&self.pool).await {
            Ok(pending) if !pending.is_empty() => {
                let (pushed, push_errors, push_api_calls) =
                    self.process_actions_resolving_instances(&pending).await;
                result.actions_pushed = pushed;
                result.errors.extend(push_errors);
                total_api_calls += push_api_calls;
            }
            Ok(_) => {}
            Err(e) => {
                result
                    .errors
                    .push(format!("Failed to load pending actions: {}", e));
            }
        }

        // Check pinned pipeline statuses and emit notifications on transitions
        self.check_pinned_pipeline_statuses().await;

        // Auto-merge claims are not processed here: they have their own,
        // faster lane in the sync loop (AUTO_MERGE_CHECK_SECS).

        // Process auto-run (manual job) claims.
        self.process_auto_run_claims().await;

        // Clean up completed sync queue entries to prevent unbounded table growth
        if let Err(e) = sync_queue::cleanup_synced(&self.pool).await {
            log::warn!("Failed to cleanup synced actions: {}", e);
        }

        // Calculate duration
        result.duration_ms = start.elapsed().as_millis() as i64;

        // Update status
        {
            let mut status = self.status.write().await;
            status.is_syncing = false;
            status.last_sync_time = Some(now());
            status.last_sync_mr_count = result.mr_count;

            status.last_error = if result.errors.is_empty() {
                None
            } else {
                Some(result.errors.join("; "))
            };

            // Update action counts
            let (pending, failed) = sync_queue::get_action_counts(&self.pool).await?;
            status.pending_actions = pending;
            status.failed_actions = failed;

            // Check cache size
            let cache_size = self.get_cache_size().await.unwrap_or(0);
            status.cache_size_bytes = cache_size;
            status.cache_size_warning = cache_size >= CACHE_SIZE_WARNING_BYTES;

            // Log warning if approaching limit
            if status.cache_size_warning {
                result.errors.push(format!(
                    "Cache size warning: {:.1}MB of {:.0}MB limit",
                    cache_size as f64 / 1024.0 / 1024.0,
                    CACHE_SIZE_LIMIT_BYTES as f64 / 1024.0 / 1024.0
                ));
            }
        }

        // Emit complete or failed event
        if result.errors.is_empty() {
            self.emit_event(
                SYNC_PROGRESS_EVENT,
                &SyncProgressPayload {
                    phase: SyncPhase::Complete,
                    message: format!(
                        "Sync complete: {} MRs in {}ms",
                        result.mr_count, result.duration_ms
                    ),
                    processed: Some(result.mr_count),
                    total: Some(result.mr_count),
                    is_error: false,
                },
            );
        } else {
            self.emit_event(
                SYNC_PROGRESS_EVENT,
                &SyncProgressPayload {
                    phase: SyncPhase::Failed,
                    message: result.errors.join("; "),
                    processed: Some(result.mr_count),
                    total: None,
                    is_error: true,
                },
            );
        }

        // Log the sync operation
        self.log_sync_operation(
            "sync_complete",
            if result.errors.is_empty() {
                "success"
            } else {
                "error"
            },
            None,
            Some(format!(
                "Synced {} MRs, purged {}, pushed {} actions",
                result.mr_count, result.purged_count, result.actions_pushed
            )),
            Some(result.duration_ms),
        )
        .await?;

        // Record total sync run metric
        if let Err(e) = self.record_metric(
            &sync_run_id,
            "total",
            None,
            None,
            result.duration_ms,
            total_api_calls,
            result.mr_count as u64,
        ).await {
            log::warn!("Failed to record total sync metric: {}", e);
        }

        // Populate result with total API calls
        result.api_calls = total_api_calls;

        // Summary log line
        log::info!(
            "[sync] run={} total_ms={} api_calls={} mr_count={}",
            sync_run_id,
            result.duration_ms,
            total_api_calls,
            result.mr_count
        );

        Ok(result)
    }

    /// Sync a single GitLab instance.
    async fn sync_instance(
        &self,
        instance: &GitLabInstanceRow,
        sync_run_id: &str,
        force: bool,
    ) -> Result<SyncResult, AppError> {
        let instance_start = Instant::now();
        let config = self.config.read().await;
        eprintln!(
            "[sync] sync_instance: url={}, has_token={}",
            instance.url,
            instance.token.is_some(),
        );

        // Get token from DB
        let token = instance.token.clone().ok_or_else(|| {
            eprintln!(
                "[sync] ERROR: No token for instance {} (id={})",
                instance.url, instance.id
            );
            AppError::authentication_expired_for_instance(
                "GitLab token missing. Please re-authenticate.",
                instance.id,
                &instance.url,
            )
        })?;

        // Create GitLab client
        let client = GitLabClient::new(GitLabClientConfig {
            base_url: instance.url.clone(),
            token: token.clone(),
            timeout_secs: 30,
        })
        .map_err(|e| {
            // Enrich auth errors with instance info
            if e.is_authentication_expired() {
                AppError::authentication_expired_for_instance(
                    "GitLab token expired or revoked. Please re-authenticate.",
                    instance.id,
                    &instance.url,
                )
            } else {
                e
            }
        })?;

        let mut result = SyncResult {
            mr_count: 0,
            purged_count: 0,
            actions_pushed: 0,
            errors: Vec::new(),
            duration_ms: 0,
            api_calls: 0,
        };

        // Resolve the authenticated user ONCE per instance — also used for
        // approval checks in sync_mr() to avoid per-MR API calls and
        // transient-failure false negatives. The result is cached for the
        // session (keyed by token) so validate_token only hits the API on the
        // first sync after startup or after a re-authentication.
        let cached_user = {
            let cache = self.cached_instance_users.read().await;
            cache
                .get(&instance.id)
                .filter(|c| c.token == token)
                .map(|c| (c.user_id, c.username.clone()))
        };
        let (current_user_id, current_username): (Option<i64>, Option<String>) = match cached_user {
            Some((user_id, username)) => (Some(user_id), Some(username)),
            None => match client.validate_token().await {
                Ok(user) => {
                    let _ = sqlx::query(
                        "UPDATE gitlab_instances SET authenticated_username = ? WHERE id = ? AND (authenticated_username IS NULL OR authenticated_username != ?)"
                    )
                    .bind(&user.username)
                    .bind(instance.id)
                    .bind(&user.username)
                    .execute(&self.pool)
                    .await;
                    self.cached_instance_users.write().await.insert(
                        instance.id,
                        CachedInstanceUser {
                            token: token.clone(),
                            user_id: user.id,
                            username: user.username.clone(),
                        },
                    );
                    (Some(user.id), Some(user.username))
                }
                Err(_) => (None, None),
            },
        };

        // Emit fetching_mrs event
        self.emit_progress(
            SyncPhase::FetchingMrs,
            format!("Fetching MRs from {}", instance.url),
        );

        // The batched GraphQL state fetch (approvals + pipeline) needs MR iids,
        // but waiting for the list fetches would serialize two network round
        // trips. Instead, speculate with the open MRs cached from the previous
        // sync and run the batch CONCURRENTLY with the list fetches; MRs new
        // since then are covered by a top-up batch below (usually empty).
        let speculative_groups: Vec<(String, Vec<i64>)> = {
            let rows: Vec<(String, i64)> = sqlx::query_as(
                "SELECT project_name, iid FROM merge_requests
                 WHERE instance_id = ? AND state = 'opened'
                   AND project_name IS NOT NULL AND project_name != ''",
            )
            .bind(instance.id)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();

            let mut groups: HashMap<String, Vec<i64>> = HashMap::new();
            for (path, iid) in rows {
                groups.entry(path).or_default().push(iid);
            }
            groups.into_iter().collect()
        };

        // Fetch MR lists and the speculative state batch concurrently —
        // reuse username from validate_token above
        let (fetch_result, batch_result) = tokio::join!(
            self.fetch_mrs_for_instance(
                &client,
                &config,
                current_username.as_deref().unwrap_or("unknown"),
                instance.id,
            ),
            async {
                if speculative_groups.is_empty() {
                    Ok(HashMap::new())
                } else {
                    client.batch_fetch_mr_states(&speculative_groups).await
                }
            }
        );

        let (mrs, fetch_complete) = match fetch_result {
            Ok(fetched) => (fetched.mrs, fetched.complete),
            Err(e) => {
                // If auth expired, propagate the error with instance info
                if e.is_authentication_expired() {
                    return Err(AppError::authentication_expired_for_instance(
                        "GitLab token expired or revoked. Please re-authenticate.",
                        instance.id,
                        &instance.url,
                    ));
                }
                result.errors.push(format!("Failed to fetch MRs: {}", e));
                // Fetch failed outright — incomplete, so soft-purge stays disabled.
                (Vec::new(), false)
            }
        };

        // Drop the config read guard before mutable borrows
        drop(config);

        // Snapshot pre-sync ready state for authored MRs (for transition detection)
        let mr_ids: Vec<i64> = mrs.iter().map(|mr| mr.id).collect();
        let pre_sync_ready = self.get_ready_states(&mr_ids).await;

        // Collect the speculative batch result. On error every MR falls back
        // to per-MR REST inside sync_mr.
        let mut mr_states: HashMap<(String, i64), BatchedMrState> = match batch_result {
            Ok(states) => states,
            Err(e) => {
                log::warn!(
                    "[sync] Batched MR state fetch failed, falling back to per-MR REST: {}",
                    e
                );
                HashMap::new()
            }
        };

        // Top-up batch for MRs the speculation didn't cover (new since the
        // last sync, or first run with an empty cache). Usually empty.
        {
            let mut missing: HashMap<String, Vec<i64>> = HashMap::new();
            for mr in mrs.iter() {
                let path = extract_project_path(&mr.web_url);
                if !path.is_empty() && !mr_states.contains_key(&(path.clone(), mr.iid)) {
                    missing.entry(path).or_default().push(mr.iid);
                }
            }
            if !missing.is_empty() {
                let groups: Vec<(String, Vec<i64>)> = missing.into_iter().collect();
                match client.batch_fetch_mr_states(&groups).await {
                    Ok(states) => mr_states.extend(states),
                    Err(e) => {
                        log::warn!(
                            "[sync] Top-up MR state fetch failed, falling back to per-MR REST: {}",
                            e
                        );
                    }
                }
            }
        }

        // Process MRs concurrently with bounded parallelism
        let instance_id = instance.id;
        let mut synced_local_mr_ids: Vec<i64> = Vec::new();
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_MRS));
        let mut join_set = tokio::task::JoinSet::new();
        let mrs_shared = Arc::new(mrs);

        for mr in mrs_shared.iter() {
            let permit = semaphore.clone().acquire_owned().await.unwrap();
            let engine = self.clone();
            let client = client.clone();
            let sync_run_id = sync_run_id.to_string();
            let state = mr_states.remove(&(extract_project_path(&mr.web_url), mr.iid));
            let mr = mr.clone();
            join_set.spawn(async move {
                let mr_iid = mr.iid;
                let res = engine
                    .sync_mr(instance_id, &client, &mr, current_user_id, &sync_run_id, force, state)
                    .await;
                drop(permit);
                (mr_iid, res)
            });
        }
        // Unwrap Arc for post-loop operations (all tasks have their own clones now)
        let mrs = Arc::try_unwrap(mrs_shared).unwrap_or_else(|arc| (*arc).clone());

        while let Some(task_result) = join_set.join_next().await {
            match task_result {
                Ok((_mr_iid, Ok(local_mr_id))) => {
                    synced_local_mr_ids.push(local_mr_id);
                    result.mr_count += 1;
                }
                Ok((mr_iid, Err(e))) => {
                    if e.is_authentication_expired() {
                        self.emit_event(
                            AUTH_EXPIRED_EVENT,
                            &AuthExpiredPayload {
                                instance_id: e.get_expired_instance_id().unwrap_or(instance.id),
                                instance_url: e
                                    .get_expired_instance_url()
                                    .unwrap_or(&instance.url)
                                    .to_string(),
                                message: format!(
                                    "Authentication expired for {}. Please re-authenticate.",
                                    instance.url
                                ),
                            },
                        );
                    }
                    result.errors.push(format!("MR !{}: {}", mr_iid, e));
                }
                Err(join_err) => {
                    result
                        .errors
                        .push(format!("MR task panicked: {}", join_err));
                }
            }
        }

        // Detect MR ready-to-merge transitions and emit notifications
        self.check_mr_ready_transitions(&mr_ids, &pre_sync_ready, &mrs, current_username.as_deref())
            .await;

        // Fetch and cache project titles for any new project IDs
        self.cache_project_titles(instance.id, &client, &mrs).await;

        // Refresh gitattributes cache for projects with MRs (if stale or missing)
        self.refresh_gitattributes_for_projects(instance.id, &mrs)
            .await;

        // Sync user avatars (non-fatal)
        self.sync_user_avatars(instance, &mrs).await;

        // Purge merged/closed MRs.
        //
        // We run purge when:
        //   a) At least one MR synced successfully (normal case), OR
        //   b) GitLab returned zero open MRs (mrs is empty) — meaning all MRs
        //      were merged/closed, so we still need to soft/hard-purge them.
        //
        // We skip purge ONLY when GitLab returned MRs but all sync tasks failed
        // (network/auth issue) — to avoid accidentally deleting valid local data.
        //
        // Soft-purge (marking a cached opened MR as merged because it's missing
        // from this fetch) is gated on `fetch_complete`: if any scope fetch failed
        // or the result was truncated, a missing MR may simply not have been
        // fetched — marking it merged would be wrong (and caused live MRs, e.g.
        // bot-assigned ones, to flicker between merged/opened). Hard-purge of
        // already-merged rows is always safe and still runs.
        let should_purge = !synced_local_mr_ids.is_empty() || mrs.is_empty();
        if should_purge {
            self.emit_progress(SyncPhase::Purging, "Purging merged/closed MRs");
            result.purged_count = self
                .purge_closed_mrs(instance.id, &synced_local_mr_ids, fetch_complete)
                .await?;
        } else if !mrs.is_empty() {
            log::warn!(
                "[sync] Skipping purge for instance {}: all {} MR tasks failed",
                instance.id,
                mrs.len()
            );
        }

        // NOTE: pending sync-queue actions are pushed once per sync run in
        // run_sync() (not per instance) — instances sync concurrently and the
        // queue has no per-instance claim, so pushing here would double-process.

        // Refresh cached issues on a slower cadence than MRs.
        self.maybe_sync_issues(instance, &mut result).await;

        // Capture API call count from this instance's client
        result.api_calls = client.call_count();

        // Record instance-level metrics
        if let Err(e) = self.record_metric(
            sync_run_id,
            "instance",
            Some(instance.id),
            None,
            instance_start.elapsed().as_millis() as i64,
            result.api_calls,
            result.mr_count as u64,
        ).await {
            log::warn!("Failed to record instance metric: {}", e);
        }

        Ok(result)
    }

    /// Refresh the issue cache for `instance` if enough time has passed since
    /// the last refresh (controlled by `SyncConfig::issue_interval_secs`).
    /// Errors are collected into `result` but do not fail the MR sync.
    async fn maybe_sync_issues(&self, instance: &GitLabInstanceRow, result: &mut SyncResult) {
        let interval_secs = { self.config.read().await.issue_interval_secs };
        let due = {
            let last = self.last_issue_sync.read().await;
            last.get(&instance.id)
                .map(|t| wall_elapsed(*t) >= Duration::from_secs(interval_secs))
                .unwrap_or(true)
        };
        if !due {
            return;
        }

        match crate::commands::issues::sync_assigned_issues(&self.pool, instance.id).await {
            Ok(count) => {
                eprintln!(
                    "[sync] Refreshed {} issues for instance {}",
                    count, instance.url
                );
                self.last_issue_sync
                    .write()
                    .await
                    .insert(instance.id, SystemTime::now());
                self.emit_event(
                    ISSUES_UPDATED_EVENT,
                    &IssuesUpdatedPayload {
                        instance_id: instance.id,
                        count,
                    },
                );
            }
            Err(e) => {
                log::warn!("Failed to sync issues for {}: {}", instance.url, e);
                result
                    .errors
                    .push(format!("Issues sync failed ({}): {}", instance.url, e));
            }
        }
    }

    /// Fetch MRs for an instance based on scope configuration.
    async fn fetch_mrs_for_instance(
        &self,
        client: &GitLabClient,
        config: &SyncConfig,
        username: &str,
        instance_id: i64,
    ) -> Result<FetchedMrs, AppError> {
        let mut all_mrs: Vec<GitLabMergeRequest> = Vec::new();
        // Tracks whether we successfully fetched every scope without truncation.
        // The soft-purge ("opened MR not in this fetch must have merged") is only
        // safe when the fetch was complete — otherwise a transient scope failure
        // or truncation would falsely mark live MRs as merged.
        let mut complete = true;

        // Merge a scope's results, skipping ids already collected from another scope.
        fn merge_unique(all_mrs: &mut Vec<GitLabMergeRequest>, data: Vec<GitLabMergeRequest>) {
            for mr in data {
                if !all_mrs.iter().any(|m: &GitLabMergeRequest| m.id == mr.id) {
                    all_mrs.push(mr);
                }
            }
        }

        // The three scopes:
        // - authored: the user's own MRs
        // - reviewing: MRs where the user is a reviewer (excluding own, drafts,
        //   and ones already approved by the user)
        // - assigned: covers MRs authored by someone else (e.g. Renovate bot)
        //   but assigned to the user — not picked up by the other scopes.
        //   Drafts are intentionally included; the "My MRs" view applies its
        //   own draft toggle.
        let authored_query = MergeRequestsQuery {
            state: Some("opened".to_string()),
            scope: Some("created_by_me".to_string()),
            per_page: Some(100),
            ..Default::default()
        };
        let reviewing_query = MergeRequestsQuery {
            state: Some("opened".to_string()),
            scope: Some("all".to_string()),
            reviewer_username: Some(username.to_string()),
            draft: Some("no".to_string()), // Exclude draft/WIP MRs
            not_author_username: Some(username.to_string()), // Exclude own MRs
            not_approved_by_usernames: Some(username.to_string()), // Exclude already approved
            per_page: Some(100),
            ..Default::default()
        };
        let assigned_query = MergeRequestsQuery {
            state: Some("opened".to_string()),
            scope: Some("assigned_to_me".to_string()),
            per_page: Some(100),
            ..Default::default()
        };

        // Fourth, user-defined scope (issue #28): all open MRs matching the
        // instance's custom filter. Fail-open on DB errors — a broken filter
        // must never block the reviewer-based sync.
        let custom_filter = crate::db::custom_filter::get_custom_filter(&self.pool, instance_id)
            .await
            .unwrap_or_else(|e| {
                eprintln!("[sync] failed to load custom filter (skipping): {}", e);
                None
            })
            .filter(|f| f.enabled);
        let custom_query = custom_filter
            .as_ref()
            .map(MergeRequestsQuery::from_custom_filter);

        eprintln!(
            "[sync] Fetching authored/reviewing/assigned MRs for user '{}' concurrently",
            username
        );

        // All scopes are independent — fetch them concurrently. The custom
        // scope is optional; when disabled its future resolves to None.
        let custom_fetch = async {
            match custom_query.as_ref() {
                Some(q) => Some(client.list_merge_requests(q).await),
                None => None,
            }
        };
        let (authored, reviewing, assigned, custom) = tokio::join!(
            client.list_merge_requests(&authored_query),
            client.list_merge_requests(&reviewing_query),
            client.list_merge_requests(&assigned_query),
            custom_fetch,
        );

        let mut scope_results = vec![
            ("authored", authored),
            ("reviewing", reviewing),
            ("assigned", assigned),
        ];
        if let Some(result) = custom {
            scope_results.push(("custom-filter", result));
        }

        for (scope, result) in scope_results {
            match result {
                Ok(response) => {
                    eprintln!(
                        "[sync] Received {} {} MRs from GitLab",
                        response.data.len(),
                        scope
                    );
                    // A scope with more pages than we fetched is an incomplete view:
                    // a cached MR missing from this fetch may simply be on a later
                    // page, so soft-purge must be disabled this cycle.
                    if response.pagination.next_page.is_some() {
                        complete = false;
                        eprintln!(
                            "[sync] {} MR fetch has more pages — soft-purge disabled this cycle",
                            scope
                        );
                    }
                    merge_unique(&mut all_mrs, response.data);
                }
                // Auth failures must propagate so the caller can prompt re-auth.
                Err(e) if e.is_authentication_expired() => return Err(e),
                Err(e) => {
                    complete = false;
                    eprintln!("[sync] {} MR fetch failed (continuing): {}", scope, e);
                }
            }
        }

        // Limit to max MRs per sync. A truncated fetch is incomplete: we can no
        // longer tell a dropped MR apart from a merged one, so disable soft-purge.
        if all_mrs.len() > config.max_mrs_per_sync {
            all_mrs.truncate(config.max_mrs_per_sync);
            complete = false;
            eprintln!(
                "[sync] MR fetch truncated to {} — soft-purge disabled this cycle",
                config.max_mrs_per_sync
            );
        }

        Ok(FetchedMrs { mrs: all_mrs, complete })
    }

    /// Sync a single MR (metadata, diff, comments, approval status).
    ///
    /// `prefetched_state` carries approval + pipeline data already fetched in
    /// bulk via GraphQL; when None the data is fetched per-MR over REST.
    #[allow(clippy::too_many_arguments)]
    async fn sync_mr(
        &self,
        instance_id: i64,
        client: &GitLabClient,
        mr: &GitLabMergeRequest,
        current_user_id: Option<i64>,
        sync_run_id: &str,
        force: bool,
        prefetched_state: Option<BatchedMrState>,
    ) -> Result<i64, AppError> {
        let start = Instant::now();

        // Check if MR already exists and fetch cached updated_at for skip logic
        let existing: Option<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT id, updated_at FROM merge_requests WHERE instance_id = ? AND project_id = ? AND iid = ?",
        )
        .bind(instance_id)
        .bind(mr.project_id)
        .bind(mr.iid)
        .fetch_optional(&self.pool)
        .await?;
        let is_new = existing.is_none();
        let cached_updated_at = existing.and_then(|(_, ts)| ts);

        // Upsert MR metadata and get the canonical DB row id
        // (may differ from mr.id if the row already existed with a different PK)
        let local_mr_id = self.upsert_mr(instance_id, mr, current_user_id).await.map_err(|e| {
            eprintln!("[sync] MR !{}: upsert_mr failed: {}", mr.iid, e);
            e
        })?;

        // Approval state must be refreshed every sync — GitLab doesn't update
        // updated_at on approve/unapprove, so the skip-unchanged optimization
        // below can't cover approvals safely. The same goes for head pipeline
        // status, which the list endpoint no longer includes (GitLab 14.5+)
        // and which the "MR ready to merge" notification depends on.
        //
        // Normally both arrive via the instance-wide batched GraphQL query
        // (prefetched_state). The REST path below is the fallback when the
        // batch failed or didn't cover this MR.
        let (approvals_result, pipeline_status) = match prefetched_state {
            Some(state) => {
                let pipeline_status = if mr.head_pipeline.is_none() {
                    state.head_pipeline_status
                } else {
                    None
                };
                (Ok(state.approvals), pipeline_status)
            }
            None => {
                let needs_pipeline_fetch = mr.head_pipeline.is_none();
                tokio::join!(
                    client.get_mr_approvals(mr.project_id, mr.iid),
                    async {
                        if needs_pipeline_fetch {
                            match client.get_merge_request(mr.project_id, mr.iid).await {
                                Ok(detail) => detail.head_pipeline.map(|p| p.status),
                                Err(e) => {
                                    log::warn!("Failed to fetch MR detail for pipeline status (MR !{}): {}", mr.iid, e);
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    }
                )
            }
        };

        // Update head_pipeline_status from individual MR fetch if list didn't include it
        if let Some(status) = &pipeline_status {
            if let Err(e) = sqlx::query(
                "UPDATE merge_requests SET head_pipeline_status = ? WHERE id = ?",
            )
            .bind(status)
            .bind(local_mr_id)
            .execute(&self.pool)
            .await
            {
                log::warn!("Failed to update head_pipeline_status for MR !{}: {}", mr.iid, e);
            }
        }

        match approvals_result {
            Ok(approvals) => {
                // Use pre-fetched current_user_id (hoisted to sync_instance) to avoid
                // per-MR validate_token() calls and transient-failure false negatives
                let remote_user_has_approved = current_user_id.map_or(false, |uid| {
                    approvals.approved_by.iter().any(|a| a.user.id == uid)
                });

                let approval_status = if approvals.approved {
                    "approved"
                } else {
                    "pending"
                };
                let approvals_count = approvals.approvals_required - approvals.approvals_left;

                // Guard: check for pending/in-flight approval actions in sync_queue.
                // If present, preserve the optimistic DB value to prevent stale API data
                // from overwriting a local approve/unapprove the user just performed.
                // Note: unapprove actions also use action_type = 'approve' (distinguished by payload)
                let has_pending_approval_action: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM sync_queue WHERE mr_id = ? AND action_type = 'approve' AND status IN ('pending', 'syncing')"
                )
                .bind(local_mr_id)
                .fetch_one(&self.pool)
                .await
                .unwrap_or(0);

                let user_has_approved = if has_pending_approval_action > 0 && !remote_user_has_approved {
                    // Pending local action exists and remote doesn't reflect it yet —
                    // read and preserve the current (optimistic) DB value
                    let current: bool = sqlx::query_scalar(
                        "SELECT user_has_approved FROM merge_requests WHERE id = ?"
                    )
                    .bind(local_mr_id)
                    .fetch_optional(&self.pool)
                    .await
                    .unwrap_or(None)
                    .unwrap_or(remote_user_has_approved);

                    log::info!(
                        "[sync] MR !{}: preserving local approval state (pending action in queue, remote={})",
                        mr.iid, remote_user_has_approved
                    );
                    current
                } else {
                    remote_user_has_approved
                };

                sqlx::query(
                    "UPDATE merge_requests SET
                        approval_status = ?,
                        approvals_count = ?,
                        approvals_required = ?,
                        user_has_approved = ?
                     WHERE id = ?",
                )
                .bind(approval_status)
                .bind(approvals_count)
                .bind(approvals.approvals_required)
                .bind(user_has_approved)
                .bind(local_mr_id)
                .execute(&self.pool)
                .await?;

                // Upsert per-reviewer status
                self.upsert_reviewers(local_mr_id, mr, &approvals).await;
            }
            Err(e) => {
                // Non-critical - log and continue
                log::warn!("Failed to fetch approvals for MR {}: {}", mr.iid, e);
            }
        }

        // Emit event AFTER approval fields are written (when available) so the
        // frontend sees correct state. Always emit even if approvals fetch failed
        // so the frontend knows about new/updated MRs.
        self.emit_mr_updated(
            local_mr_id,
            instance_id,
            mr.iid,
            if is_new {
                MrUpdateType::Created
            } else {
                MrUpdateType::Updated
            },
        );

        // Skip expensive API calls (diff, comments) if MR hasn't changed.
        // Approvals are always fetched above since GitLab doesn't update
        // updated_at on approve/unapprove.
        let fresh_updated_at = parse_iso_timestamp(&mr.updated_at);
        let mut mr_unchanged = !force && !is_new && cached_updated_at == Some(fresh_updated_at);

        // Even if the MR looks unchanged, re-fetch if it has no cached files.
        // This handles MRs that were synced before file caching completed.
        if mr_unchanged {
            let cached_file_count: (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM file_versions WHERE mr_id = ?"
            )
            .bind(local_mr_id)
            .fetch_one(&self.pool)
            .await
            .unwrap_or((0,));

            if cached_file_count.0 == 0 {
                log::info!(
                    "[sync] MR !{}: unchanged but has 0 cached files, re-fetching",
                    mr.iid
                );
                mr_unchanged = false;
            }
        }

        if mr_unchanged {
            log::info!(
                "[sync] MR !{}: unchanged (updated_at={}), skipping diff/comments",
                mr.iid, mr.updated_at
            );

            let mr_duration_ms = start.elapsed().as_millis() as i64;
            self.log_sync_operation(
                "sync_mr",
                "skipped",
                Some(local_mr_id),
                None,
                Some(mr_duration_ms),
            )
            .await?;

            if let Err(e) = self.record_metric(
                sync_run_id, "mr", Some(instance_id), Some(mr.iid),
                mr_duration_ms, 0, 0,
            ).await {
                log::warn!("Failed to record MR metric: {}", e);
            }

            return Ok(local_mr_id);
        }

        // Emit progress events before concurrent fetch
        self.emit_progress(
            SyncPhase::FetchingDiff,
            format!("Fetching diff for MR !{}", mr.iid),
        );
        self.emit_progress(
            SyncPhase::FetchingComments,
            format!("Fetching comments for MR !{}", mr.iid),
        );

        // Fetch diff and comments concurrently
        let diff_start = Instant::now();
        let (diff_result, comments_result) = tokio::join!(
            client.get_merge_request_diff(mr.project_id, mr.iid),
            client.list_discussions(mr.project_id, mr.iid)
        );

        // Process diff result first (cache_file_contents depends on it)
        match diff_result {
            Ok(diff) => {
                // Get previously cached SHAs before upserting (for skip-unchanged logic)
                let prev_shas =
                    crate::db::file_cache::get_cached_diff_shas(&self.pool, local_mr_id)
                        .await
                        .unwrap_or(None);

                self.upsert_diff(local_mr_id, &diff).await.map_err(|e| {
                    eprintln!("[sync] MR !{}: upsert_diff failed: {}", mr.iid, e);
                    e
                })?;

                // Emit diff_updated event
                self.emit_mr_updated(local_mr_id, instance_id, mr.iid, MrUpdateType::DiffUpdated);

                // Record diff phase metric
                if let Err(e) = self.record_metric(
                    sync_run_id, "diff", Some(instance_id), Some(mr.iid),
                    diff_start.elapsed().as_millis() as i64, 0,
                    diff.diffs.len() as u64,
                ).await {
                    log::warn!("Failed to record diff metric: {}", e);
                }

                // Pre-cache full file content for instant viewing
                let file_cache_start = Instant::now();
                self.cache_file_contents(
                    local_mr_id,
                    mr.project_id,
                    &extract_project_path(&mr.web_url),
                    instance_id,
                    client,
                    &diff,
                    prev_shas.as_ref(),
                )
                .await;

                // Record file_cache phase metric
                if let Err(e) = self.record_metric(
                    sync_run_id, "file_cache", Some(instance_id), Some(mr.iid),
                    file_cache_start.elapsed().as_millis() as i64, 0,
                    diff.diffs.len() as u64,
                ).await {
                    log::warn!("Failed to record file_cache metric: {}", e);
                }
            }
            Err(e) => {
                self.log_sync_operation(
                    "fetch_diff",
                    "error",
                    Some(local_mr_id),
                    Some(e.to_string()),
                    None,
                )
                .await?;
            }
        }

        // Process comments result (fetch happened concurrently with diff via join!)
        let comments_start = diff_start; // Both started at the same time
        match comments_result {
            Ok(discussions) => {
                self.upsert_discussions(local_mr_id, &discussions)
                    .await
                    .map_err(|e| {
                        eprintln!("[sync] MR !{}: upsert_discussions failed: {}", mr.iid, e);
                        e
                    })?;

                // Emit comments_updated event
                self.emit_mr_updated(
                    local_mr_id,
                    instance_id,
                    mr.iid,
                    MrUpdateType::CommentsUpdated,
                );

                // Record comments phase metric
                if let Err(e) = self.record_metric(
                    sync_run_id, "comments", Some(instance_id), Some(mr.iid),
                    comments_start.elapsed().as_millis() as i64, 0,
                    discussions.len() as u64,
                ).await {
                    log::warn!("Failed to record comments metric: {}", e);
                }
            }
            Err(e) => {
                self.log_sync_operation(
                    "fetch_comments",
                    "error",
                    Some(local_mr_id),
                    Some(e.to_string()),
                    None,
                )
                .await?;
            }
        }

        // Log successful sync
        let mr_duration_ms = start.elapsed().as_millis() as i64;
        self.log_sync_operation(
            "sync_mr",
            "success",
            Some(local_mr_id),
            None,
            Some(mr_duration_ms),
        )
        .await?;

        // Record MR-level metric
        if let Err(e) = self.record_metric(
            sync_run_id,
            "mr",
            Some(instance_id),
            Some(mr.iid),
            mr_duration_ms,
            0,
            0,
        ).await {
            log::warn!("Failed to record MR metric: {}", e);
        }

        Ok(local_mr_id)
    }

    /// Fetch and cache project titles for any project IDs not already in the projects table.
    async fn cache_project_titles(
        &self,
        instance_id: i64,
        client: &GitLabClient,
        mrs: &[GitLabMergeRequest],
    ) {
        // Collect unique project IDs
        let mut project_ids: Vec<i64> = mrs.iter().map(|mr| mr.project_id).collect();
        project_ids.sort_unstable();
        project_ids.dedup();

        // Find which ones are missing from cache
        let missing =
            match project::get_missing_project_ids(&self.pool, instance_id, &project_ids).await {
                Ok(ids) => ids,
                Err(e) => {
                    log::warn!("Failed to check cached project IDs: {}", e);
                    return;
                }
            };

        if missing.is_empty() {
            return;
        }

        eprintln!("[sync] Fetching {} missing project title(s)", missing.len());

        for project_id in missing {
            match client.get_project(project_id).await {
                Ok(gitlab_project) => {
                    let project = Project {
                        id: gitlab_project.id,
                        instance_id,
                        name: gitlab_project.name,
                        name_with_namespace: gitlab_project.name_with_namespace,
                        path_with_namespace: gitlab_project.path_with_namespace,
                        web_url: gitlab_project.web_url,
                        created_at: gitlab_project.created_at,
                        updated_at: gitlab_project.updated_at,
                        starred: false,
                        custom_name: None,
                    };
                    if let Err(e) = project::upsert_project(&self.pool, &project).await {
                        log::warn!("Failed to cache project {}: {}", project_id, e);
                    }
                }
                Err(e) => {
                    log::warn!("Failed to fetch project {}: {}", project_id, e);
                }
            }
        }
    }

    /// Refresh gitattributes cache for all projects that have MRs in the current sync.
    ///
    /// Only refreshes projects whose cache is stale (>24h) or missing.
    /// Runs alongside MR sync but doesn't block or slow down MR data processing.
    async fn refresh_gitattributes_for_projects(
        &self,
        instance_id: i64,
        mrs: &[GitLabMergeRequest],
    ) {
        // Collect unique project IDs
        let mut project_ids: Vec<i64> = mrs.iter().map(|mr| mr.project_id).collect();
        project_ids.sort_unstable();
        project_ids.dedup();

        for project_id in project_ids {
            match crate::commands::gitattributes::refresh_gitattributes_if_stale(
                &self.pool,
                instance_id,
                project_id,
            )
            .await
            {
                Ok(refreshed) => {
                    if refreshed {
                        eprintln!(
                            "[sync] Refreshed gitattributes cache for project {}",
                            project_id
                        );
                    }
                }
                Err(e) => {
                    log::warn!(
                        "Failed to refresh gitattributes for project {}: {}",
                        project_id,
                        e
                    );
                }
            }
        }
    }

    /// Sync user avatars for MR authors and reviewers.
    async fn sync_user_avatars(&self, instance: &GitLabInstanceRow, mrs: &[GitLabMergeRequest]) {
        use std::collections::HashMap;

        // Collect unique (username, avatar_url) pairs from authors and reviewers
        let mut users: HashMap<String, Option<String>> = HashMap::new();
        for mr in mrs {
            users
                .entry(mr.author.username.clone())
                .or_insert_with(|| mr.author.avatar_url.clone());
            if let Some(reviewers) = &mr.reviewers {
                for r in reviewers {
                    users
                        .entry(r.username.clone())
                        .or_insert_with(|| r.avatar_url.clone());
                }
            }
        }

        let user_list: Vec<(String, Option<String>)> = users.into_iter().collect();

        match crate::services::avatar::sync_avatars(
            &self.pool,
            instance.id,
            &instance.url,
            instance.session_cookie.as_deref(),
            &user_list,
        )
        .await
        {
            Ok(count) => {
                if count > 0 {
                    eprintln!(
                        "[sync] Downloaded {} avatar(s) for instance {}",
                        count, instance.id
                    );
                }
            }
            Err(e) => {
                eprintln!("[sync] Avatar sync error (non-fatal): {}", e);
            }
        }
    }

    /// Upsert MR metadata into the database.
    /// Returns the canonical DB row id (which may differ from mr.id if the row already existed).
    async fn upsert_mr(
        &self,
        instance_id: i64,
        mr: &GitLabMergeRequest,
        current_user_id: Option<i64>,
    ) -> Result<i64, AppError> {
        let created_at = parse_iso_timestamp(&mr.created_at);
        let updated_at = parse_iso_timestamp(&mr.updated_at);
        let merged_at = mr.merged_at.as_ref().map(|s| parse_iso_timestamp(s));
        let labels_json = serde_json::to_string(&mr.labels).unwrap_or_else(|_| "[]".to_string());
        let reviewers_json = mr
            .reviewers
            .as_ref()
            .map(|r| {
                serde_json::to_string(&r.iter().map(|u| &u.username).collect::<Vec<_>>())
                    .unwrap_or_else(|_| "[]".to_string())
            })
            .unwrap_or_else(|| "[]".to_string());
        let project_name = extract_project_path(&mr.web_url);
        let head_pipeline_status = mr.head_pipeline.as_ref().map(|p| p.status.clone());

        // Flag MRs assigned to the authenticated user (matched by user id).
        // Falls back to false when the user id is unknown (token validation failed).
        let assigned_to_me = match (current_user_id, mr.assignees.as_ref()) {
            (Some(uid), Some(assignees)) => assignees.iter().any(|a| a.id == uid),
            _ => false,
        };

        // Set state_changed_at when MR arrives from GitLab in merged/closed state.
        // On conflict, only update state_changed_at if the state is actually changing
        // from opened → merged/closed (preserve existing timestamp otherwise).
        let state_changed_at: Option<i64> = if mr.state != "opened" {
            Some(now())
        } else {
            None
        };

        sqlx::query(
            r#"
            INSERT INTO merge_requests (
                id, instance_id, iid, project_id, title, description,
                author_username, source_branch, target_branch, state, web_url,
                created_at, updated_at, merged_at, labels, reviewers, cached_at,
                project_name, head_pipeline_status, state_changed_at, assigned_to_me
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(instance_id, project_id, iid) DO UPDATE SET
                title = excluded.title,
                description = excluded.description,
                state = excluded.state,
                updated_at = excluded.updated_at,
                merged_at = excluded.merged_at,
                labels = excluded.labels,
                reviewers = excluded.reviewers,
                cached_at = excluded.cached_at,
                project_name = excluded.project_name,
                assigned_to_me = excluded.assigned_to_me,
                head_pipeline_status = COALESCE(excluded.head_pipeline_status, merge_requests.head_pipeline_status),
                state_changed_at = CASE
                    WHEN excluded.state != 'opened' AND merge_requests.state = 'opened'
                        THEN excluded.state_changed_at
                    WHEN excluded.state = 'opened'
                        THEN NULL
                    ELSE merge_requests.state_changed_at
                END
            "#,
        )
        .bind(mr.id)
        .bind(instance_id)
        .bind(mr.iid)
        .bind(mr.project_id)
        .bind(&mr.title)
        .bind(&mr.description)
        .bind(&mr.author.username)
        .bind(&mr.source_branch)
        .bind(&mr.target_branch)
        .bind(&mr.state)
        .bind(&mr.web_url)
        .bind(created_at)
        .bind(updated_at)
        .bind(merged_at)
        .bind(&labels_json)
        .bind(&reviewers_json)
        .bind(now())
        .bind(&project_name)
        .bind(&head_pipeline_status)
        .bind(state_changed_at)
        .bind(assigned_to_me)
        .execute(&self.pool)
        .await?;

        // Read back the canonical DB row id (may differ from mr.id if row already existed)
        let (db_id,): (i64,) = sqlx::query_as(
            "SELECT id FROM merge_requests WHERE instance_id = ? AND project_id = ? AND iid = ?",
        )
        .bind(instance_id)
        .bind(mr.project_id)
        .bind(mr.iid)
        .fetch_one(&self.pool)
        .await?;

        Ok(db_id)
    }

    /// Upsert diff data into the database.
    async fn upsert_diff(&self, mr_id: i64, diff: &GitLabDiffVersion) -> Result<(), AppError> {
        // Calculate file stats
        let file_count = diff.diffs.len() as i64;
        let mut additions = 0i64;
        let mut deletions = 0i64;
        let mut combined_content = String::new();

        for file_diff in &diff.diffs {
            // Count additions/deletions from diff content
            for line in file_diff.diff.lines() {
                if line.starts_with('+') && !line.starts_with("+++") {
                    additions += 1;
                } else if line.starts_with('-') && !line.starts_with("---") {
                    deletions += 1;
                }
            }

            // Build combined diff content
            combined_content.push_str(&format!("--- a/{}\n", file_diff.old_path));
            combined_content.push_str(&format!("+++ b/{}\n", file_diff.new_path));
            combined_content.push_str(&file_diff.diff);
            combined_content.push('\n');
        }

        // Upsert main diff record
        sqlx::query(
            r#"
            INSERT INTO diffs (mr_id, content, base_sha, head_sha, start_sha, file_count, additions, deletions, cached_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(mr_id) DO UPDATE SET
                content = excluded.content,
                base_sha = excluded.base_sha,
                head_sha = excluded.head_sha,
                start_sha = excluded.start_sha,
                file_count = excluded.file_count,
                additions = excluded.additions,
                deletions = excluded.deletions,
                cached_at = excluded.cached_at
            "#,
        )
        .bind(mr_id)
        .bind(&combined_content)
        .bind(&diff.base_commit_sha)
        .bind(&diff.head_commit_sha)
        .bind(&diff.start_commit_sha)
        .bind(file_count)
        .bind(additions)
        .bind(deletions)
        .bind(now())
        .execute(&self.pool)
        .await?;

        // Delete existing diff files and insert new ones
        sqlx::query("DELETE FROM diff_files WHERE mr_id = ?")
            .bind(mr_id)
            .execute(&self.pool)
            .await?;

        for (position, file_diff) in diff.diffs.iter().enumerate() {
            let change_type = if file_diff.new_file {
                "added"
            } else if file_diff.deleted_file {
                "deleted"
            } else if file_diff.renamed_file {
                "renamed"
            } else {
                "modified"
            };

            // Count per-file additions/deletions
            let mut file_additions = 0i64;
            let mut file_deletions = 0i64;
            for line in file_diff.diff.lines() {
                if line.starts_with('+') && !line.starts_with("+++") {
                    file_additions += 1;
                } else if line.starts_with('-') && !line.starts_with("---") {
                    file_deletions += 1;
                }
            }

            sqlx::query(
                r#"
                INSERT INTO diff_files (mr_id, old_path, new_path, change_type, additions, deletions, file_position, diff_content)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                "#,
            )
            .bind(mr_id)
            .bind(&file_diff.old_path)
            .bind(&file_diff.new_path)
            .bind(change_type)
            .bind(file_additions)
            .bind(file_deletions)
            .bind(position as i64)
            .bind(&file_diff.diff)
            .execute(&self.pool)
            .await?;
        }

        Ok(())
    }

    /// Pre-cache full file content (base + head) for instant diff viewing.
    ///
    /// Iterates over each changed file in the diff, skips binary files,
    /// and fetches both base and head versions from GitLab. Individual
    /// file failures are logged but do not fail the entire sync.
    ///
    /// If `prev_shas` matches the current diff SHAs, all file fetching is
    /// skipped entirely. If SHAs changed, only files without an existing
    /// cached version are fetched.
    async fn cache_file_contents(
        &self,
        mr_id: i64,
        project_id: i64,
        project_full_path: &str,
        instance_id: i64,
        client: &GitLabClient,
        diff: &GitLabDiffVersion,
        prev_shas: Option<&(String, String)>,
    ) {
        // If base_sha and head_sha are unchanged, skip all file fetching
        if let Some((prev_base, prev_head)) = prev_shas {
            if prev_base == &diff.base_commit_sha && prev_head == &diff.head_commit_sha {
                log::debug!(
                    "SHAs unchanged for MR {}, skipping file content fetch",
                    mr_id
                );
                return;
            }

            // SHAs changed — purge stale cached file versions so they get re-fetched
            log::debug!(
                "SHAs changed for MR {}, purging cached file versions",
                mr_id
            );
            if let Err(e) =
                crate::db::file_cache::delete_file_versions_for_mr(&self.pool, mr_id).await
            {
                log::warn!("Failed to purge file versions for MR {}: {}", mr_id, e);
            }
        }

        let instance_id_str = instance_id.to_string();

        // Filter out binary files (by extension) before fetching anything.
        let non_binary_diffs: Vec<_> = diff
            .diffs
            .iter()
            .filter(|fd| !is_binary_extension(&fd.new_path) && !is_binary_extension(&fd.old_path))
            .collect();

        // Build the two sides: base-side paths at base_commit_sha, head-side
        // paths at head_commit_sha. A path is only fetched if it isn't already
        // cached for that version (the existing DB-dedup check).
        let mut base_paths: Vec<String> = Vec::new();
        let mut head_paths: Vec<String> = Vec::new();
        let mut skipped: u32 = 0;

        for file_diff in &non_binary_diffs {
            let change_type = if file_diff.new_file {
                "added"
            } else if file_diff.deleted_file {
                "deleted"
            } else {
                "modified"
            };

            // Base version for non-added files
            if change_type != "added" {
                let cached =
                    crate::db::file_cache::has_cached_version(&self.pool, mr_id, &file_diff.old_path, "base")
                        .await
                        .unwrap_or(false);
                if cached {
                    skipped += 1;
                } else {
                    base_paths.push(file_diff.old_path.clone());
                }
            }

            // Head version for non-deleted files
            if change_type != "deleted" {
                let cached =
                    crate::db::file_cache::has_cached_version(&self.pool, mr_id, &file_diff.new_path, "head")
                        .await
                        .unwrap_or(false);
                if cached {
                    skipped += 1;
                } else {
                    head_paths.push(file_diff.new_path.clone());
                }
            }
        }

        // De-duplicate paths within a side (the same path can legitimately appear
        // once, but guard against duplicate diff entries).
        base_paths.sort();
        base_paths.dedup();
        head_paths.sort();
        head_paths.dedup();

        self.cache_file_side(
            mr_id,
            project_id,
            project_full_path,
            &instance_id_str,
            client,
            &diff.base_commit_sha,
            "base",
            base_paths,
        )
        .await;

        self.cache_file_side(
            mr_id,
            project_id,
            project_full_path,
            &instance_id_str,
            client,
            &diff.head_commit_sha,
            "head",
            head_paths,
        )
        .await;

        if skipped > 0 {
            log::debug!(
                "Skipped {} already-cached file versions for MR {}",
                skipped,
                mr_id
            );
        }
    }

    /// Fetch and cache one side (all `paths` at `ref_sha` for `version`) using a
    /// batched GraphQL query, falling back to per-file REST for any path the
    /// GraphQL response can't safely satisfy.
    #[allow(clippy::too_many_arguments)]
    async fn cache_file_side(
        &self,
        mr_id: i64,
        project_id: i64,
        project_full_path: &str,
        instance_id_str: &str,
        client: &GitLabClient,
        ref_sha: &str,
        version: &str,
        paths: Vec<String>,
    ) {
        if paths.is_empty() {
            return;
        }

        // Try the batched GraphQL path first (one round trip per GRAPHQL_BATCH_SIZE
        // chunk). Paths it can't safely satisfy are collected for REST fallback.
        // A hard GraphQL failure (field unsupported, project inaccessible, etc.)
        // falls the entire side back to REST — exactly today's behaviour.
        let rest_fallback: Vec<String> = if project_full_path.is_empty() {
            paths
        } else {
            match client
                .batch_fetch_file_contents(project_full_path, ref_sha, &paths)
                .await
            {
                Ok(contents) => {
                    let mut misses = Vec::new();
                    for path in paths {
                        match contents.get(&path) {
                            Some(content) => {
                                self.store_file_content(
                                    mr_id,
                                    project_id,
                                    instance_id_str,
                                    &path,
                                    version,
                                    content,
                                )
                                .await;
                            }
                            None => misses.push(path),
                        }
                    }
                    if !misses.is_empty() {
                        log::debug!(
                            "GraphQL blob batch missed {} {} file(s) for MR {}; using REST fallback",
                            misses.len(),
                            version,
                            mr_id
                        );
                    }
                    misses
                }
                Err(e) => {
                    log::warn!(
                        "GraphQL blob batch failed for MR {} ({} side, {} files): {} — falling back to REST",
                        mr_id,
                        version,
                        paths.len(),
                        e
                    );
                    paths
                }
            }
        };

        if rest_fallback.is_empty() {
            return;
        }

        use futures::stream::{self, StreamExt};
        const MAX_CONCURRENT_FILE_FETCHES: usize = 6;

        stream::iter(rest_fallback)
            .for_each_concurrent(MAX_CONCURRENT_FILE_FETCHES, |path| {
                let client = client.clone();
                async move {
                    match client.get_file_content(project_id, &path, ref_sha).await {
                        Ok(content) => {
                            self.store_file_content(
                                mr_id,
                                project_id,
                                instance_id_str,
                                &path,
                                version,
                                &content,
                            )
                            .await;
                        }
                        Err(e) => {
                            log::warn!("Failed to fetch {} content for {}: {}", version, path, e);
                        }
                    }
                }
            })
            .await;
    }

    /// SHA-256 hash `content` and upsert it into `file_blobs` + `file_versions`.
    /// Shared by both the GraphQL and REST fetch paths so cache writes are
    /// identical regardless of how the content was fetched.
    async fn store_file_content(
        &self,
        mr_id: i64,
        project_id: i64,
        instance_id_str: &str,
        path: &str,
        version: &str,
        content: &str,
    ) {
        use sha2::{Digest, Sha256};

        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        let sha = format!("{:x}", hasher.finalize());
        let size_bytes = content.len() as i64;

        if let Err(e) =
            crate::db::file_cache::upsert_file_blob(&self.pool, &sha, content, size_bytes).await
        {
            log::warn!("Failed to cache {} blob for {}: {}", version, path, e);
        }
        if let Err(e) = crate::db::file_cache::upsert_file_version(
            &self.pool,
            mr_id,
            path,
            version,
            &sha,
            instance_id_str,
            project_id,
        )
        .await
        {
            log::warn!("Failed to cache {} version for {}: {}", version, path, e);
        }
    }

    /// Upsert discussions (comments) into the database.
    async fn upsert_discussions(
        &self,
        mr_id: i64,
        discussions: &[GitLabDiscussion],
    ) -> Result<(), AppError> {
        for discussion in discussions {
            for note in &discussion.notes {
                let file_path = note
                    .position
                    .as_ref()
                    .and_then(|p| p.new_path.as_ref().or(p.old_path.as_ref()));
                let old_line = note.position.as_ref().and_then(|p| p.old_line);
                let new_line = note.position.as_ref().and_then(|p| p.new_line);

                let created_at = parse_iso_timestamp(&note.created_at);
                let updated_at = parse_iso_timestamp(&note.updated_at);

                // A queued edit or delete of this note is newer than what was
                // fetched (and nothing would remove a resurrected comment).
                sqlx::query(
                    r#"
                    INSERT INTO comments (
                        id, mr_id, discussion_id, author_username, body,
                        file_path, old_line, new_line, resolved, resolvable, system,
                        created_at, updated_at, cached_at, is_local
                    )
                    SELECT ?1, ?2, ?3, ?4,
                           COALESCE((
                             SELECT json_extract(payload, '$.body') FROM sync_queue
                             WHERE mr_id = ?2 AND action_type = 'editcomment'
                               AND status IN ('pending', 'syncing')
                               AND json_extract(payload, '$.note_id') = ?1
                             ORDER BY id DESC LIMIT 1
                           ), ?5),
                           ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 0
                    WHERE NOT EXISTS (
                      SELECT 1 FROM sync_queue
                      WHERE mr_id = ?2 AND action_type = 'deletecomment'
                        AND status IN ('pending', 'syncing')
                        AND json_extract(payload, '$.note_id') = ?1
                    )
                    ON CONFLICT(id) DO UPDATE SET
                        body = excluded.body,
                        resolved = excluded.resolved,
                        updated_at = excluded.updated_at,
                        cached_at = excluded.cached_at
                    "#,
                )
                .bind(note.id)
                .bind(mr_id)
                .bind(&discussion.id)
                .bind(&note.author.username)
                .bind(&note.body)
                .bind(file_path)
                .bind(old_line)
                .bind(new_line)
                .bind(note.resolved.unwrap_or(false))
                .bind(note.resolvable)
                .bind(note.system)
                .bind(created_at)
                .bind(updated_at)
                .bind(now())
                .execute(&self.pool)
                .await?;
            }
        }

        // Clean up local comments that have been synced and now exist as GitLab comments.
        // Local comments have negative IDs and is_local=1; once the GitLab version is fetched,
        // the local duplicate should be removed.
        sqlx::query(
            r#"
            DELETE FROM comments
            WHERE mr_id = ? AND is_local = 1 AND id < 0
              AND id IN (
                SELECT local_reference_id FROM sync_queue
                WHERE status IN ('synced', 'discarded') AND local_reference_id IS NOT NULL
              )
            "#,
        )
        .bind(mr_id)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Upsert per-reviewer approval statuses for a merge request.
    ///
    /// Combines the MR's assigned reviewers list with the approvals endpoint data
    /// to determine each reviewer's status: approved, pending, or (future) changes_requested.
    async fn upsert_reviewers(
        &self,
        mr_id: i64,
        mr: &GitLabMergeRequest,
        approvals: &crate::services::gitlab_client::MergeRequestApprovals,
    ) {
        // Delete existing reviewers for this MR (full replace per sync cycle)
        if let Err(e) = sqlx::query("DELETE FROM mr_reviewers WHERE mr_id = ?")
            .bind(mr_id)
            .execute(&self.pool)
            .await
        {
            log::warn!("Failed to delete old reviewers for MR {}: {}", mr_id, e);
            return;
        }

        // Build a set of approved usernames for quick lookup
        let approved_usernames: std::collections::HashSet<&str> = approvals
            .approved_by
            .iter()
            .map(|a| a.user.username.as_str())
            .collect();

        // Use the MR's reviewers list as the source of truth for who is assigned
        let reviewers = mr.reviewers.as_deref().unwrap_or(&[]);
        for reviewer in reviewers {
            let status = if approved_usernames.contains(reviewer.username.as_str()) {
                "approved"
            } else {
                "pending"
            };

            if let Err(e) = sqlx::query(
                r#"
                INSERT INTO mr_reviewers (mr_id, username, status, cached_at)
                VALUES (?, ?, ?, ?)
                "#,
            )
            .bind(mr_id)
            .bind(&reviewer.username)
            .bind(status)
            .bind(now())
            .execute(&self.pool)
            .await
            {
                log::warn!(
                    "Failed to upsert reviewer {} for MR {}: {}",
                    reviewer.username,
                    mr_id,
                    e
                );
            }
        }

        // Also add approved users who may not be in the reviewers list
        for approved in &approvals.approved_by {
            if !reviewers
                .iter()
                .any(|r| r.username == approved.user.username)
            {
                if let Err(e) = sqlx::query(
                    r#"
                    INSERT OR IGNORE INTO mr_reviewers (mr_id, username, status, cached_at)
                    VALUES (?, ?, 'approved', ?)
                    "#,
                )
                .bind(mr_id)
                .bind(&approved.user.username)
                .bind(now())
                .execute(&self.pool)
                .await
                {
                    log::warn!(
                        "Failed to upsert approved-only reviewer {} for MR {}: {}",
                        approved.user.username,
                        mr_id,
                        e
                    );
                }
            }
        }
    }

    /// Purge merged/closed MRs that are no longer open on GitLab.
    ///
    /// Two-pass purge for merged/closed MRs.
    ///
    /// Pass 1 (soft-purge): MRs not in the synced list that are still 'opened'
    ///   → update state to 'merged' and set `state_changed_at` so the frontend
    ///   can show a graceful banner.
    /// Pass 2 (hard-purge): MRs in 'merged'/'closed' state whose
    ///   `state_changed_at` is older than 24 hours → actually delete from DB.
    ///
    /// Both candidate sets are collected up-front (before the UPDATE) to ensure
    /// soft-purged MRs are not immediately hard-deleted in the same cycle.
    /// Merged/closed MRs are retained for 24 hours so the user sees a proper
    /// status banner instead of "Not found".
    async fn purge_closed_mrs(
        &self,
        instance_id: i64,
        synced_local_mr_ids: &[i64],
        allow_soft_purge: bool,
    ) -> Result<i64, AppError> {
        let open_mr_ids = synced_local_mr_ids;

        // --- Collect both candidate sets BEFORE any mutations ---
        // This prevents Pass 2 from catching MRs that were just soft-purged in Pass 1.

        // Soft-purge candidates are only collected when the fetch was complete.
        // On an incomplete fetch a missing MR may just not have been fetched, so
        // we must not infer it merged.
        let soft_purge_rows: Vec<(i64, i64)> = if !allow_soft_purge {
            Vec::new()
        } else if open_mr_ids.is_empty() {
            sqlx::query_as(
                "SELECT id, iid FROM merge_requests WHERE instance_id = ? AND state = 'opened'",
            )
            .bind(instance_id)
            .fetch_all(&self.pool)
            .await?
        } else {
            let placeholders: Vec<String> =
                (0..open_mr_ids.len()).map(|_| "?".to_string()).collect();
            let query = format!(
                "SELECT id, iid FROM merge_requests WHERE instance_id = ? AND state = 'opened' AND id NOT IN ({})",
                placeholders.join(", ")
            );
            let mut q = sqlx::query_as(&query).bind(instance_id);
            for id in open_mr_ids {
                q = q.bind(*id);
            }
            q.fetch_all(&self.pool).await?
        };

        // Hard-purge candidates: merged/closed MRs whose state_changed_at is >24h ago.
        // MRs without state_changed_at (legacy rows) are also eligible.
        let cutoff = now() - 24 * 60 * 60; // 24 hours ago
        let hard_purge_rows: Vec<(i64, i64)> = if open_mr_ids.is_empty() {
            sqlx::query_as(
                "SELECT id, iid FROM merge_requests WHERE instance_id = ? AND state != 'opened' AND (state_changed_at IS NULL OR state_changed_at <= ?)",
            )
            .bind(instance_id)
            .bind(cutoff)
            .fetch_all(&self.pool)
            .await?
        } else {
            let placeholders: Vec<String> =
                (0..open_mr_ids.len()).map(|_| "?".to_string()).collect();
            let query = format!(
                "SELECT id, iid FROM merge_requests WHERE instance_id = ? AND state != 'opened' AND (state_changed_at IS NULL OR state_changed_at <= ?) AND id NOT IN ({})",
                placeholders.join(", ")
            );
            let mut q = sqlx::query_as(&query).bind(instance_id).bind(cutoff);
            for id in open_mr_ids {
                q = q.bind(*id);
            }
            q.fetch_all(&self.pool).await?
        };

        // --- Pass 1: Soft-purge — mark opened MRs as merged ---
        if !soft_purge_rows.is_empty() {
            let soft_ids: Vec<i64> = soft_purge_rows.iter().map(|(id, _)| *id).collect();
            let placeholders: Vec<String> =
                (0..soft_ids.len()).map(|_| "?".to_string()).collect();
            // Backfill merged_at when missing so the "recently merged" window on
            // the My MRs page can surface auto-merged work. GitLab's real merge
            // timestamp isn't known here, but "noticed merged at now" is the
            // best approximation we have without an extra fetch.
            let now_ts = now();
            let query = format!(
                "UPDATE merge_requests SET state = 'merged', state_changed_at = ?, merged_at = COALESCE(merged_at, ?) WHERE id IN ({})",
                placeholders.join(", ")
            );
            let mut q = sqlx::query(&query).bind(now_ts).bind(now_ts);
            for id in &soft_ids {
                q = q.bind(*id);
            }
            q.execute(&self.pool).await?;

            // Emit updated events so the frontend refetches and sees merged state
            for (mr_id, iid) in &soft_purge_rows {
                self.emit_mr_updated(*mr_id, instance_id, *iid, MrUpdateType::Updated);
            }

            log::info!(
                "[sync] Soft-purged {} MRs (marked as merged) for instance {}",
                soft_purge_rows.len(),
                instance_id
            );
        }

        // --- Pass 2: Hard-purge — delete MRs that were already merged/closed before this cycle ---

        // Delete file versions for each hard-purged MR
        for (mr_id, _iid) in &hard_purge_rows {
            if let Err(e) =
                crate::db::file_cache::delete_file_versions_for_mr(&self.pool, *mr_id).await
            {
                log::warn!("Failed to delete file versions for MR {}: {}", mr_id, e);
            }
        }

        // Delete the MRs themselves
        let purged = if hard_purge_rows.is_empty() {
            0i64
        } else {
            let hard_ids: Vec<i64> = hard_purge_rows.iter().map(|(id, _)| *id).collect();
            let placeholders: Vec<String> =
                (0..hard_ids.len()).map(|_| "?".to_string()).collect();
            let query = format!(
                "DELETE FROM merge_requests WHERE id IN ({})",
                placeholders.join(", ")
            );
            let mut q = sqlx::query(&query);
            for id in &hard_ids {
                q = q.bind(*id);
            }
            let result = q.execute(&self.pool).await?;
            result.rows_affected() as i64
        };

        // Emit purged events for each hard-deleted MR
        for (mr_id, iid) in &hard_purge_rows {
            self.emit_mr_updated(*mr_id, instance_id, *iid, MrUpdateType::Purged);
        }

        // Clean up orphaned blobs after file version deletion
        if !hard_purge_rows.is_empty() {
            if let Err(e) = crate::db::file_cache::delete_orphaned_blobs(&self.pool).await {
                log::warn!("Failed to delete orphaned blobs: {}", e);
            }
        }

        if purged > 0 || !soft_purge_rows.is_empty() {
            self.log_sync_operation(
                "purge_mrs",
                "success",
                None,
                Some(format!(
                    "Soft-purged {} MRs, hard-purged {} MRs",
                    soft_purge_rows.len(),
                    purged
                )),
                None,
            )
            .await?;
        }

        Ok(purged)
    }

    /// Flush only approval-type pending actions immediately.
    ///
    /// Fetches pending actions matching any of the given types, creates a
    /// GitLab client for each instance, and processes each action. Other
    /// queued action types are left untouched. If no matching actions are
    /// pending, this is a no-op.
    async fn flush_actions_by_types(&self, action_types: &[ActionType]) -> Result<(), AppError> {
        // Collect pending actions for all requested types
        let mut actions = Vec::new();
        for action_type in action_types {
            actions
                .extend(sync_queue::get_pending_actions_by_type(&self.pool, *action_type).await?);
        }

        if actions.is_empty() {
            eprintln!("[sync] No pending actions to flush for {:?}", action_types);
            return Ok(());
        }

        // Process actions in order; created_at is in whole seconds, so ids break ties
        actions.sort_by_key(|a| (a.created_at, a.id));

        eprintln!(
            "[sync] Flushing {} action(s) for {:?}",
            actions.len(),
            action_types
        );

        self.process_actions_resolving_instances(&actions).await;

        Ok(())
    }

    /// Process queued actions, resolving the correct GitLab client for each
    /// action's instance (one client per instance, reused across actions).
    ///
    /// Used by both the per-run action push in run_sync() and the immediate
    /// flush commands. Emits an action-synced event per processed action.
    ///
    /// Local comments are intentionally NOT deleted here — upsert_discussions
    /// cleans them up once the GitLab version has been fetched, preventing a
    /// flash where the comment disappears before the server version is in the DB.
    ///
    /// Returns (success_count, errors, api_calls).
    async fn process_actions_resolving_instances(
        &self,
        actions: &[crate::models::sync_action::SyncAction],
    ) -> (i64, Vec<String>, u64) {
        let mut success_count = 0i64;
        let mut errors: Vec<String> = Vec::new();

        let instances = match self.get_gitlab_instances().await {
            Ok(i) => i,
            Err(e) => {
                errors.push(format!("Failed to load GitLab instances: {}", e));
                return (0, errors, 0);
            }
        };

        let mut clients: HashMap<i64, GitLabClient> = HashMap::new();

        for action in actions {
            // Find the instance for this action's MR
            let instance_id: Option<i64> = match sqlx::query_scalar(
                "SELECT instance_id FROM merge_requests WHERE id = ?",
            )
            .bind(action.mr_id)
            .fetch_optional(&self.pool)
            .await
            {
                Ok(id) => id,
                Err(e) => {
                    errors.push(format!(
                        "Action {}: failed to resolve instance: {}",
                        action.id, e
                    ));
                    continue;
                }
            };

            let Some(instance_id) = instance_id else {
                eprintln!(
                    "[sync] No instance found for MR {} (action {}), skipping",
                    action.mr_id, action.id
                );
                continue;
            };

            // Reuse one client per instance across actions
            if !clients.contains_key(&instance_id) {
                let Some(instance) = instances.iter().find(|i| i.id == instance_id) else {
                    eprintln!(
                        "[sync] Instance {} not found for action {}, skipping",
                        instance_id, action.id
                    );
                    continue;
                };

                let Some(token) = &instance.token else {
                    eprintln!(
                        "[sync] No token for instance {} (action {}), skipping",
                        instance.url, action.id
                    );
                    continue;
                };

                match GitLabClient::new(GitLabClientConfig {
                    base_url: instance.url.clone(),
                    token: token.clone(),
                    timeout_secs: 30,
                }) {
                    Ok(c) => {
                        clients.insert(instance_id, c);
                    }
                    Err(e) => {
                        eprintln!(
                            "[sync] Failed to create client for instance {}: {}",
                            instance.url, e
                        );
                        continue;
                    }
                }
            }
            let client = clients.get(&instance_id).expect("client inserted above");

            let Some(result) =
                sync_processor::process_action(client, &self.pool, action.id).await
            else {
                continue; // Overtaken by a newer action or a delete
            };

            // Emit action-synced event
            self.emit_event(
                ACTION_SYNCED_EVENT,
                &ActionSyncedPayload {
                    action_id: action.id,
                    action_type: action.action_type.clone(),
                    success: result.success,
                    error: result.error.clone(),
                    mr_id: action.mr_id,
                    local_reference_id: action.local_reference_id,
                },
            );

            if result.success {
                success_count += 1;
                eprintln!(
                    "[sync] Pushed action {} ({}) successfully",
                    action.id, action.action_type
                );
            } else if let Some(err) = &result.error {
                errors.push(format!("Action {}: {}", action.id, err));
                eprintln!(
                    "[sync] Action {} ({}) failed: {}",
                    action.id, action.action_type, err
                );
            }
        }

        let api_calls = clients.values().map(|c| c.call_count()).sum();
        (success_count, errors, api_calls)
    }

    /// Check pinned pipeline project statuses and emit notification events on transitions.
    ///
    /// Queries all pinned pipeline projects across all instances, fetches their
    /// latest pipeline status from GitLab, compares with the previously stored
    /// status, and emits `notification:pipeline-changed` for any transitions.
    /// The first fetch per project establishes a baseline without emitting.
    async fn check_pinned_pipeline_statuses(&self) {
        // Check notification settings first
        let settings =
            match crate::db::notification_settings::get_notification_settings(&self.pool).await {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("Failed to read notification settings for pipeline check: {}", e);
                    return;
                }
            };

        if !settings.pipeline_status_pinned {
            return;
        }

        // Get all instances
        let instances = match self.get_gitlab_instances().await {
            Ok(i) => i,
            Err(e) => {
                log::warn!("Failed to get instances for pipeline check: {}", e);
                return;
            }
        };

        for instance in &instances {
            let token = match &instance.token {
                Some(t) => t.clone(),
                None => continue,
            };

            let client = match GitLabClient::new(GitLabClientConfig {
                base_url: instance.url.clone(),
                token,
                timeout_secs: 30,
            }) {
                Ok(c) => c,
                Err(_) => continue,
            };

            // Query pinned pipeline projects for this instance
            let pinned_projects: Vec<PinnedPipelineProject> = sqlx::query_as(
                r#"
                SELECT pp.project_id, p.name_with_namespace, p.web_url
                FROM pipeline_projects pp
                JOIN projects p ON p.id = pp.project_id AND p.instance_id = pp.instance_id
                WHERE pp.instance_id = ? AND pp.pinned = 1
                "#,
            )
            .bind(instance.id)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();

            if pinned_projects.is_empty() {
                continue;
            }

            eprintln!(
                "[sync] Checking pipeline statuses for {} pinned project(s) on {}",
                pinned_projects.len(),
                instance.url
            );

            // Fetch latest pipeline for each pinned project
            let futures = pinned_projects.iter().map(|project| {
                let client = client.clone();
                let project_id = project.project_id;
                async move { (project_id, client.get_latest_pipeline(project_id).await) }
            });

            let results = futures::future::join_all(futures).await;

            for (project_id, result) in results {
                let project_name = pinned_projects
                    .iter()
                    .find(|p| p.project_id == project_id)
                    .map(|p| p.name_with_namespace.as_str())
                    .unwrap_or("unknown");

                let pipeline = match result {
                    Ok(Some(p)) => p,
                    Ok(None) => {
                        eprintln!(
                            "[sync] No pipelines found for project {} ({})",
                            project_name, project_id
                        );
                        continue;
                    }
                    Err(e) => {
                        eprintln!(
                            "[sync] Failed to fetch pipeline for project {} ({}): {}",
                            project_name, project_id, e
                        );
                        continue;
                    }
                };

                let key = (instance.id, project_id);
                let mut prev_statuses = self.previous_pipeline_statuses.write().await;

                if let Some(old_status) = prev_statuses.get(&key) {
                    if *old_status != pipeline.status {
                        eprintln!(
                            "[sync] Pipeline status changed for {}: {} → {}",
                            project_name, old_status, pipeline.status
                        );

                        self.emit_event(
                            PIPELINE_STATUS_CHANGED_EVENT,
                            &PipelineStatusChangedPayload {
                                project_name: project_name.to_string(),
                                old_status: old_status.clone(),
                                new_status: pipeline.status.clone(),
                                ref_name: pipeline.ref_name.clone(),
                                web_url: pipeline.web_url.clone(),
                                instance_id: instance.id,
                                project_id,
                                pipeline_id: pipeline.id,
                            },
                        );
                    } else {
                        eprintln!(
                            "[sync] Pipeline status unchanged for {}: {} (ref: {})",
                            project_name, pipeline.status, pipeline.ref_name
                        );
                    }
                } else {
                    eprintln!(
                        "[sync] Pipeline baseline set for {}: {} (ref: {})",
                        project_name, pipeline.status, pipeline.ref_name
                    );
                }

                // Store current status (first fetch establishes baseline)
                prev_statuses.insert(key, pipeline.status);
            }
        }
    }

    /// Check if an MR is ready to merge based on its DB state.
    ///
    /// Ready condition: approval_status = 'approved' AND approvals_count >= approvals_required
    /// AND head_pipeline_status = 'success'.
    fn is_mr_ready(row: &MrReadyState) -> bool {
        row.approval_status.as_deref() == Some("approved")
            && row.approvals_count.unwrap_or(0) >= row.approvals_required.unwrap_or(1)
            && row.head_pipeline_status.as_deref() == Some("success")
    }

    /// Query the ready-to-merge state for a set of MR IDs from the database.
    ///
    /// Returns a map of MR ID → ready state (true/false). MRs not in the DB
    /// are not included (meaning they were new and had no prior state).
    async fn get_ready_states(&self, mr_ids: &[i64]) -> std::collections::HashMap<i64, bool> {
        let mut result = std::collections::HashMap::new();
        if mr_ids.is_empty() {
            return result;
        }

        let placeholders: Vec<String> = (0..mr_ids.len()).map(|_| "?".to_string()).collect();
        let query = format!(
            "SELECT id, approval_status, approvals_count, approvals_required, head_pipeline_status FROM merge_requests WHERE id IN ({})",
            placeholders.join(", ")
        );

        let mut q = sqlx::query_as::<_, MrReadyState>(&query);
        for id in mr_ids {
            q = q.bind(*id);
        }

        match q.fetch_all(&self.pool).await {
            Ok(rows) => {
                for row in rows {
                    result.insert(row.id, Self::is_mr_ready(&row));
                }
            }
            Err(e) => {
                log::warn!("Failed to query pre-sync MR states: {}", e);
            }
        }

        result
    }

    /// Check for MR ready-to-merge transitions and emit notification events.
    ///
    /// Compares pre-sync state with post-sync state. Only emits for MRs where
    /// the current user is an assignee and the MR transitioned from not-ready
    /// to ready, and only if notification settings have mr_ready_to_merge enabled.
    async fn check_mr_ready_transitions(
        &self,
        mr_ids: &[i64],
        pre_sync_ready: &std::collections::HashMap<i64, bool>,
        mrs: &[GitLabMergeRequest],
        current_username: Option<&str>,
    ) {
        // Need the current username to check assignee status
        let username = match current_username {
            Some(u) => u,
            None => {
                log::warn!("No current username available, skipping MR ready check");
                return;
            }
        };

        // Check notification settings first
        let settings =
            match crate::db::notification_settings::get_notification_settings(&self.pool).await {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("Failed to read notification settings: {}", e);
                    return;
                }
            };

        if !settings.mr_ready_to_merge {
            return;
        }

        // Get post-sync ready states
        let post_sync_ready = self.get_ready_states(mr_ids).await;

        for mr in mrs {
            let mr_id = mr.id;

            // Only notify for MRs where the current user is an assignee
            let is_assignee = mr
                .assignees
                .as_ref()
                .is_some_and(|a| a.iter().any(|u| u.username == username));
            if !is_assignee {
                continue;
            }

            // Skip if already notified this session
            if self.notified_mr_ready.read().await.contains(&mr_id) {
                continue;
            }

            let was_ready = pre_sync_ready.get(&mr_id).copied().unwrap_or(false);
            let is_ready = post_sync_ready.get(&mr_id).copied().unwrap_or(false);

            // Only emit on transition: not ready → ready
            if !was_ready && is_ready {
                let project_name = extract_project_path(&mr.web_url);

                self.emit_event(
                    MR_READY_EVENT,
                    &MrReadyPayload {
                        title: mr.title.clone(),
                        project_name,
                        web_url: mr.web_url.clone(),
                        mr_id: mr.id,
                    },
                );

                self.notified_mr_ready.write().await.insert(mr_id);
                eprintln!(
                    "[sync] MR !{} is now ready to merge, notification emitted",
                    mr.iid
                );
            }
        }
    }

    /// Process all open auto-merge claims.
    ///
    /// For each claim we fetch the MR's `detailed_merge_status` from GitLab and:
    /// - `mergeable` → call merge, mark merged locally, drop the claim
    /// - `need_rebase` → trigger a rebase; next tick will re-check
    /// - `conflict` → drop the claim (cannot recover automatically)
    /// - anything else (ci_must_pass, checking, not_approved, ...) → wait
    ///
    /// MR state changes are reflected in the local DB so the frontend can see
    /// the merge land via the existing `mr-updated` event flow.
    pub async fn process_auto_merge_claims(&self) {
        let claims = match auto_merge::list_active_claims_with_mr(&self.pool).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[auto-merge] Failed to list claims: {}", e);
                log::warn!("[auto-merge] Failed to list claims: {}", e);
                return;
            }
        };

        if claims.is_empty() {
            return;
        }
        // No sync-log entry per run: this runs every AUTO_MERGE_CHECK_SECS
        // and the log keeps only MAX_LOG_ENTRIES. Per-claim entries are
        // written when something changes.
        eprintln!("[auto-merge] Checking {} claim(s)", claims.len());

        // Build one GitLab client per instance and reuse across claims.
        let instances = match self.get_gitlab_instances().await {
            Ok(v) => v,
            Err(e) => {
                log::warn!("[auto-merge] Failed to load instances: {}", e);
                let _ = self
                    .log_sync_operation(
                        "auto_merge",
                        "error",
                        None,
                        Some(format!("Failed to load GitLab instances: {}", e)),
                        None,
                    )
                    .await;
                return;
            }
        };

        let mut clients: HashMap<i64, GitLabClient> = HashMap::new();
        for inst in instances {
            let Some(token) = inst.token else { continue };
            if let Ok(client) = GitLabClient::new(GitLabClientConfig {
                base_url: inst.url,
                token,
                timeout_secs: 30,
            }) {
                clients.insert(inst.id, client);
            }
        }

        for claim in claims {
            // If the MR is no longer open, drop the claim — nothing to do.
            if claim.state != "opened" {
                if let Err(e) = auto_merge::delete_claim(&self.pool, claim.mr_id).await {
                    log::warn!(
                        "[auto-merge] Failed to drop claim for !{} (state={}): {}",
                        claim.iid, claim.state, e
                    );
                }
                let _ = self
                    .log_sync_operation(
                        "auto_merge",
                        "info",
                        Some(claim.mr_id),
                        Some(format!(
                            "!{} {} — auto-merge claim removed (no longer open)",
                            claim.iid, claim.state
                        )),
                        None,
                    )
                    .await;
                self.emit_event(
                    AUTO_MERGE_UPDATED_EVENT,
                    &AutoMergeUpdatedPayload {
                        mr_id: claim.mr_id,
                        removed: true,
                        last_status: claim.last_status.clone(),
                        last_error: None,
                    },
                );
                continue;
            }

            let Some(client) = clients.get(&claim.instance_id) else {
                log::warn!(
                    "[auto-merge] No client for instance {} (mr !{})",
                    claim.instance_id, claim.iid
                );
                let _ = self
                    .log_sync_operation(
                        "auto_merge",
                        "error",
                        Some(claim.mr_id),
                        Some(format!(
                            "!{}: no GitLab client for instance {} (token missing?)",
                            claim.iid, claim.instance_id
                        )),
                        None,
                    )
                    .await;
                continue;
            };

            self.process_one_auto_merge_claim(&claim, client).await;
        }
    }

    /// Run a single tick of the auto-merge state machine for one claim.
    async fn process_one_auto_merge_claim(
        &self,
        claim: &auto_merge::AutoMergeClaimWithMr,
        client: &GitLabClient,
    ) {
        // Fetch the freshest merge status and approvals from GitLab. This is
        // the whole network cost of a check that finds nothing to do.
        let (mr_result, approvals_result) = tokio::join!(
            client.get_merge_request(claim.project_id, claim.iid),
            client.get_mr_approvals(claim.project_id, claim.iid),
        );
        let gl = match mr_result {
            Ok(gl) => gl,
            Err(e) => {
                let msg = e.to_string();
                let _ = auto_merge::record_attempt(
                    &self.pool, claim.mr_id, now(), claim.last_status.as_deref(), Some(&msg),
                ).await;
                // Checks repeat every AUTO_MERGE_CHECK_SECS: log an error
                // once, not on every retry while offline.
                if claim.last_error.as_deref() != Some(msg.as_str()) {
                    let _ = self
                        .log_sync_operation(
                            "auto_merge",
                            "error",
                            Some(claim.mr_id),
                            Some(format!("!{}: status check failed — {}", claim.iid, msg)),
                            None,
                        )
                        .await;
                }
                log::warn!(
                    "[auto-merge] check_merge_status failed for !{}: {}",
                    claim.iid, msg
                );
                self.emit_event(
                    AUTO_MERGE_UPDATED_EVENT,
                    &AutoMergeUpdatedPayload {
                        mr_id: claim.mr_id,
                        removed: false,
                        last_status: claim.last_status.clone(),
                        last_error: Some(msg),
                    },
                );
                return;
            }
        };

        // Keep the local row current between full syncs, so the UI shows
        // new approvals and pipeline results as soon as they're seen here.
        if let Err(e) = self
            .refresh_claimed_mr(claim, &gl, approvals_result.ok().as_ref())
            .await
        {
            log::warn!("[auto-merge] Failed to refresh local state for !{}: {}", claim.iid, e);
        }

        // Merged or closed elsewhere (in GitLab, or by GitLab's own auto-merge):
        // nothing left to do.
        if gl.state != "opened" {
            if let Err(e) = auto_merge::delete_claim(&self.pool, claim.mr_id).await {
                log::warn!(
                    "[auto-merge] Failed to drop claim for !{} (state={}): {}",
                    claim.iid, gl.state, e
                );
            }
            let _ = self
                .log_sync_operation(
                    "auto_merge",
                    "info",
                    Some(claim.mr_id),
                    Some(format!(
                        "!{} {} — auto-merge claim removed (no longer open)",
                        claim.iid, gl.state
                    )),
                    None,
                )
                .await;
            self.emit_event(
                AUTO_MERGE_UPDATED_EVENT,
                &AutoMergeUpdatedPayload {
                    mr_id: claim.mr_id,
                    removed: true,
                    last_status: claim.last_status.clone(),
                    last_error: None,
                },
            );
            return;
        }

        let status = gl
            .detailed_merge_status
            .clone()
            .unwrap_or_else(|| "unknown".into());

        // Record the observed status before deciding what to do — useful even
        // when we then drop the claim, so the UI can show why.
        let _ = auto_merge::record_attempt(
            &self.pool, claim.mr_id, now(), Some(&status), None,
        ).await;

        match status.as_str() {
            "mergeable" => {
                let _ = self
                    .log_sync_operation(
                        "auto_merge",
                        "info",
                        Some(claim.mr_id),
                        Some(format!("!{}: mergeable — calling merge API", claim.iid)),
                        None,
                    )
                    .await;
                eprintln!("[auto-merge] !{} is mergeable, calling merge API", claim.iid);
                log::info!("[auto-merge] !{} is mergeable, merging", claim.iid);
                match client.merge_merge_request(claim.project_id, claim.iid).await {
                    Ok(()) => {
                        // Reflect merged state in the local DB.
                        let now_ts = now();
                        if let Err(e) = sqlx::query(
                            "UPDATE merge_requests SET state = 'merged', merged_at = ?, state_changed_at = ? WHERE id = ?",
                        )
                        .bind(now_ts)
                        .bind(now_ts)
                        .bind(claim.mr_id)
                        .execute(&self.pool)
                        .await
                        {
                            log::warn!(
                                "[auto-merge] Failed to mark MR !{} merged locally: {}",
                                claim.iid, e
                            );
                        }
                        if let Err(e) = auto_merge::delete_claim(&self.pool, claim.mr_id).await {
                            log::warn!(
                                "[auto-merge] Failed to drop claim after merge for !{}: {}",
                                claim.iid, e
                            );
                        }
                        let _ = self
                            .log_sync_operation(
                                "auto_merge",
                                "success",
                                Some(claim.mr_id),
                                Some(format!("!{}: merged via auto-merge", claim.iid)),
                                None,
                            )
                            .await;
                        self.emit_mr_updated(
                            claim.mr_id,
                            claim.instance_id,
                            claim.iid,
                            MrUpdateType::Updated,
                        );
                        self.emit_event(
                            AUTO_MERGE_UPDATED_EVENT,
                            &AutoMergeUpdatedPayload {
                                mr_id: claim.mr_id,
                                removed: true,
                                last_status: Some("mergeable".into()),
                                last_error: None,
                            },
                        );
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        // If GitLab rejected the merge because a fast-forward
                        // is required, fall back to triggering a rebase. The
                        // /merge_requests/:iid endpoint can still report
                        // `mergeable` even when project settings require FF
                        // and the source branch is not ahead — only the
                        // /merge call fails.
                        if is_fast_forward_required(&msg) {
                            log::info!(
                                "[auto-merge] !{} merge failed (FF required) — triggering rebase",
                                claim.iid
                            );
                            self.trigger_rebase_for_claim(claim, client, &status, "merge rejected — fast-forward required")
                                .await;
                            return;
                        }
                        let _ = auto_merge::record_attempt(
                            &self.pool, claim.mr_id, now(), Some(&status), Some(&msg),
                        ).await;
                        let _ = self
                            .log_sync_operation(
                                "auto_merge",
                                "error",
                                Some(claim.mr_id),
                                Some(format!("!{}: merge failed — {}", claim.iid, msg)),
                                None,
                            )
                            .await;
                        log::warn!("[auto-merge] Merge failed for !{}: {}", claim.iid, msg);
                        self.emit_event(
                            AUTO_MERGE_UPDATED_EVENT,
                            &AutoMergeUpdatedPayload {
                                mr_id: claim.mr_id,
                                removed: false,
                                last_status: Some(status),
                                last_error: Some(msg),
                            },
                        );
                    }
                }
            }
            // A rebase started by an earlier check can still be running when
            // the next one comes round; GitLab reports need_rebase until it's
            // done. Wait for it rather than starting another.
            "need_rebase" if gl.rebase_in_progress == Some(true) => {
                eprintln!("[auto-merge] !{} rebase in progress — waiting", claim.iid);
            }
            "need_rebase" => {
                self.trigger_rebase_for_claim(claim, client, &status, "need_rebase reported")
                    .await;
            }
            "conflict" => {
                let _ = self
                    .log_sync_operation(
                        "auto_merge",
                        "error",
                        Some(claim.mr_id),
                        Some(format!(
                            "!{}: has conflicts — auto-merge claim removed",
                            claim.iid
                        )),
                        None,
                    )
                    .await;
                eprintln!(
                    "[auto-merge] !{} has conflicts, dropping claim",
                    claim.iid
                );
                log::info!(
                    "[auto-merge] !{} has conflicts, dropping claim",
                    claim.iid
                );
                if let Err(e) = auto_merge::delete_claim(&self.pool, claim.mr_id).await {
                    log::warn!(
                        "[auto-merge] Failed to drop claim after conflict for !{}: {}",
                        claim.iid, e
                    );
                }
                self.emit_event(
                    AUTO_MERGE_UPDATED_EVENT,
                    &AutoMergeUpdatedPayload {
                        mr_id: claim.mr_id,
                        removed: true,
                        last_status: Some(status),
                        last_error: None,
                    },
                );
            }
            other => {
                // Waiting state — just update the recorded status and try
                // again next tick. Log and notify the UI only when the status
                // changes, not on every AUTO_MERGE_CHECK_SECS tick.
                let changed = claim.last_status.as_deref() != Some(other)
                    || claim.last_error.is_some();
                if !changed {
                    return;
                }
                eprintln!(
                    "[auto-merge] !{} status={} — waiting (no merge or rebase needed yet)",
                    claim.iid, other
                );
                let _ = self
                    .log_sync_operation(
                        "auto_merge",
                        "info",
                        Some(claim.mr_id),
                        Some(format!(
                            "!{}: waiting — status {} (no merge or rebase needed yet)",
                            claim.iid, other
                        )),
                        None,
                    )
                    .await;
                self.emit_event(
                    AUTO_MERGE_UPDATED_EVENT,
                    &AutoMergeUpdatedPayload {
                        mr_id: claim.mr_id,
                        removed: false,
                        last_status: Some(status),
                        last_error: None,
                    },
                );
            }
        }
    }

    /// Write what an auto-merge check fetched (state, head pipeline,
    /// approvals, reviewers) to the local MR row, and emit `mr-updated` when
    /// any of it changed. Approvals are skipped when their request failed.
    async fn refresh_claimed_mr(
        &self,
        claim: &auto_merge::AutoMergeClaimWithMr,
        gl: &GitLabMergeRequest,
        approvals: Option<&crate::services::gitlab_client::MergeRequestApprovals>,
    ) -> Result<(), sqlx::Error> {
        type Snapshot = (String, Option<String>, Option<String>, Option<i64>, Option<i64>);
        let before: Option<Snapshot> = sqlx::query_as(
            "SELECT state, head_pipeline_status, approval_status, approvals_count, approvals_required \
             FROM merge_requests WHERE id = ?",
        )
        .bind(claim.mr_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(before) = before else { return Ok(()) };

        let pipeline = gl.head_pipeline.as_ref().map(|p| p.status.clone()).or(before.1.clone());
        let (approval_status, approvals_count, approvals_required) = match approvals {
            Some(a) => (
                Some(if a.approved { "approved" } else { "pending" }.to_string()),
                Some(a.approvals_required - a.approvals_left),
                Some(a.approvals_required),
            ),
            None => (before.2.clone(), before.3, before.4),
        };
        let after: Snapshot = (
            gl.state.clone(),
            pipeline,
            approval_status,
            approvals_count,
            approvals_required,
        );

        if let Some(a) = approvals {
            // Cheap, and keeps "who approved" in step with the count.
            self.upsert_reviewers(claim.mr_id, gl, a).await;
        }
        if after == before {
            return Ok(());
        }

        let state_changed_at = (after.0 != before.0).then(now);
        let merged_at = gl.merged_at.as_deref().map(parse_iso_timestamp);
        sqlx::query(
            "UPDATE merge_requests SET state = ?, head_pipeline_status = ?, approval_status = ?, \
                approvals_count = ?, approvals_required = ?, \
                merged_at = COALESCE(?, merged_at), \
                state_changed_at = COALESCE(?, state_changed_at) \
             WHERE id = ?",
        )
        .bind(&after.0)
        .bind(&after.1)
        .bind(&after.2)
        .bind(after.3)
        .bind(after.4)
        .bind(merged_at)
        .bind(state_changed_at)
        .bind(claim.mr_id)
        .execute(&self.pool)
        .await?;

        self.emit_mr_updated(claim.mr_id, claim.instance_id, claim.iid, MrUpdateType::Updated);
        Ok(())
    }

    /// Trigger a rebase for an auto-merge claim and log/emit appropriately.
    /// `reason` is appended to the log line so a reader can tell whether the
    /// rebase was triggered because GitLab said `need_rebase` or because a
    /// merge attempt was rejected with a fast-forward error.
    async fn trigger_rebase_for_claim(
        &self,
        claim: &auto_merge::AutoMergeClaimWithMr,
        client: &GitLabClient,
        status: &str,
        reason: &str,
    ) {
        let _ = self
            .log_sync_operation(
                "auto_merge",
                "info",
                Some(claim.mr_id),
                Some(format!(
                    "!{}: triggering rebase ({})",
                    claim.iid, reason
                )),
                None,
            )
            .await;
        eprintln!(
            "[auto-merge] !{} triggering rebase ({})",
            claim.iid, reason
        );
        log::info!(
            "[auto-merge] !{} triggering rebase ({})",
            claim.iid, reason
        );
        if let Err(e) = client
            .rebase_merge_request(claim.project_id, claim.iid)
            .await
        {
            let msg = e.to_string();
            let _ = auto_merge::record_attempt(
                &self.pool,
                claim.mr_id,
                now(),
                Some(status),
                Some(&msg),
            )
            .await;
            let _ = self
                .log_sync_operation(
                    "auto_merge",
                    "error",
                    Some(claim.mr_id),
                    Some(format!("!{}: rebase failed — {}", claim.iid, msg)),
                    None,
                )
                .await;
            log::warn!("[auto-merge] Rebase failed for !{}: {}", claim.iid, msg);
            self.emit_event(
                AUTO_MERGE_UPDATED_EVENT,
                &AutoMergeUpdatedPayload {
                    mr_id: claim.mr_id,
                    removed: false,
                    last_status: Some(status.to_string()),
                    last_error: Some(msg),
                },
            );
        } else {
            let _ = self
                .log_sync_operation(
                    "auto_merge",
                    "success",
                    Some(claim.mr_id),
                    Some(format!(
                        "!{}: rebase triggered — will re-check shortly",
                        claim.iid
                    )),
                    None,
                )
                .await;
            self.emit_event(
                AUTO_MERGE_UPDATED_EVENT,
                &AutoMergeUpdatedPayload {
                    mr_id: claim.mr_id,
                    removed: false,
                    last_status: Some(status.to_string()),
                    last_error: None,
                },
            );
        }
    }

    /// Process all auto-run claims: play armed manual jobs whose pipeline
    /// finished successfully, drop claims whose pipeline failed.
    pub async fn process_auto_run_claims(&self) {
        let claims = match auto_run::list_active_claims(&self.pool).await {
            Ok(c) => c,
            Err(e) => {
                log::warn!("[auto-run] Failed to list claims: {}", e);
                return;
            }
        };
        if claims.is_empty() {
            return;
        }
        eprintln!("[auto-run] Processor running — {} active claim(s)", claims.len());

        // Build one GitLab client per instance and reuse across claims.
        let instances = match self.get_gitlab_instances().await {
            Ok(v) => v,
            Err(e) => {
                log::warn!("[auto-run] Failed to load instances: {}", e);
                return;
            }
        };
        let mut clients: HashMap<i64, GitLabClient> = HashMap::new();
        for inst in instances {
            let Some(token) = inst.token else { continue };
            if let Ok(client) = GitLabClient::new(GitLabClientConfig {
                base_url: inst.url,
                token,
                timeout_secs: 30,
            }) {
                clients.insert(inst.id, client);
            }
        }

        for claim in claims {
            let Some(client) = clients.get(&claim.instance_id) else {
                log::warn!(
                    "[auto-run] No client for instance {} (job {})",
                    claim.instance_id, claim.job_id
                );
                continue;
            };
            self.process_one_auto_run_claim(&claim, client).await;
        }
    }

    /// Run a single tick of the auto-run state machine for one claim.
    async fn process_one_auto_run_claim(
        &self,
        claim: &auto_run::AutoRunClaimRow,
        client: &GitLabClient,
    ) {
        let pipeline = match client.get_pipeline(claim.project_id, claim.pipeline_id).await {
            Ok(p) => p,
            Err(e) => {
                self.record_auto_run_error(claim, &e.to_string()).await;
                return;
            }
        };

        // Find the armed job's current status — but only when the pipeline
        // status alone can't decide. For in-progress pipelines decide()
        // returns Wait and for failed ones DisarmPipelineFailed regardless
        // of the job, so skip the (paginated) jobs fetch on those ticks.
        // A job played manually mid-pipeline is still disarmed once the
        // pipeline settles and the fetched status shows it left `manual`.
        let job_status = if matches!(pipeline.status.as_str(), "success" | "manual") {
            let found = match client.get_pipeline_jobs(claim.project_id, claim.pipeline_id).await {
                Ok(jobs) => match jobs.into_iter().find(|j| j.id == claim.job_id) {
                    Some(j) => Some(j.status),
                    // Bridges live on a separate endpoint, so fall back to it
                    // when the job isn't in the jobs list.
                    None => client
                        .get_pipeline_bridges(claim.project_id, claim.pipeline_id)
                        .await
                        .ok()
                        .and_then(|bridges| bridges.into_iter().find(|j| j.id == claim.job_id))
                        .map(|j| j.status),
                },
                Err(e) => {
                    self.record_auto_run_error(claim, &e.to_string()).await;
                    return;
                }
            };
            // Job vanished from the pipeline (e.g. pipeline deleted/recreated):
            // treat like "gone" so the claim doesn't poll forever.
            found.unwrap_or_else(|| "gone".to_string())
        } else {
            "manual".to_string()
        };

        match crate::services::auto_run::decide(&pipeline.status, &job_status) {
            crate::services::auto_run::AutoRunDecision::Wait => {
                eprintln!(
                    "[auto-run] {} (job {}): pipeline {}, waiting",
                    claim.job_name, claim.job_id, pipeline.status
                );
                let status_changed = claim.last_status.as_deref() != Some(pipeline.status.as_str());
                let _ = auto_run::record_status(
                    &self.pool, claim.instance_id, claim.project_id, claim.job_id,
                    now(), &pipeline.status,
                ).await;
                if status_changed {
                    self.emit_auto_run_updated(claim, false, false, Some(pipeline.status), None);
                }
            }
            crate::services::auto_run::AutoRunDecision::Play => {
                eprintln!(
                    "[auto-run] {} (job {}): pipeline {} — playing",
                    claim.job_name, claim.job_id, pipeline.status
                );
                match client.play_job(claim.project_id, claim.job_id).await {
                    Ok(job) => {
                        let _ = self
                            .log_sync_operation(
                                "auto_run",
                                "success",
                                None,
                                Some(format!(
                                    "Auto-ran job '{}' on {} (pipeline #{})",
                                    claim.job_name,
                                    claim.ref_name.as_deref().unwrap_or("?"),
                                    claim.pipeline_id
                                )),
                                None,
                            )
                            .await;
                        // Not atomic with play_job: if this delete fails the
                        // next tick re-plays and gets a 4xx, which lands in
                        // the error path. Acceptable — local deletes are
                        // effectively reliable.
                        let _ = auto_run::delete_claim(
                            &self.pool, claim.instance_id, claim.project_id, claim.job_id,
                        ).await;
                        self.emit_auto_run_updated(claim, true, true, Some(pipeline.status), None);
                        self.emit_auto_run_notification(claim, true, Some(job.web_url)).await;
                    }
                    Err(e) => self.record_auto_run_error(claim, &e.to_string()).await,
                }
            }
            crate::services::auto_run::AutoRunDecision::DisarmPipelineFailed => {
                eprintln!(
                    "[auto-run] {} (job {}): pipeline {} — disarming",
                    claim.job_name, claim.job_id, pipeline.status
                );
                let _ = self
                    .log_sync_operation(
                        "auto_run",
                        "info",
                        None,
                        Some(format!(
                            "Pipeline #{} {} — auto-run of '{}' cancelled",
                            claim.pipeline_id, pipeline.status, claim.job_name
                        )),
                        None,
                    )
                    .await;
                let _ = auto_run::delete_claim(
                    &self.pool, claim.instance_id, claim.project_id, claim.job_id,
                ).await;
                self.emit_auto_run_updated(claim, true, false, Some(pipeline.status.clone()), None);
                self.emit_auto_run_notification(claim, false, Some(pipeline.web_url)).await;
            }
            crate::services::auto_run::AutoRunDecision::DisarmJobGone => {
                eprintln!(
                    "[auto-run] {} (job {}): job status {} — dropping claim silently",
                    claim.job_name, claim.job_id, job_status
                );
                let _ = auto_run::delete_claim(
                    &self.pool, claim.instance_id, claim.project_id, claim.job_id,
                ).await;
                self.emit_auto_run_updated(claim, true, false, Some(pipeline.status), None);
            }
        }
    }

    /// Record an API error for a claim; disarm + notify after 10 consecutive
    /// failures so a dead pipeline doesn't poll forever.
    async fn record_auto_run_error(&self, claim: &auto_run::AutoRunClaimRow, msg: &str) {
        log::warn!("[auto-run] job {} ({}): {}", claim.job_id, claim.job_name, msg);
        let attempts = auto_run::record_error(
            &self.pool, claim.instance_id, claim.project_id, claim.job_id, now(), msg,
        )
        .await
        .unwrap_or(0);
        if attempts >= 10 {
            let _ = auto_run::delete_claim(
                &self.pool, claim.instance_id, claim.project_id, claim.job_id,
            ).await;
            self.emit_auto_run_updated(claim, true, false, None, Some(msg.to_string()));
            self.emit_auto_run_notification(claim, false, None).await;
        } else {
            self.emit_auto_run_updated(claim, false, false, None, Some(msg.to_string()));
        }
    }

    /// Emit the query-invalidation event for one claim.
    fn emit_auto_run_updated(
        &self,
        claim: &auto_run::AutoRunClaimRow,
        removed: bool,
        played: bool,
        last_status: Option<String>,
        last_error: Option<String>,
    ) {
        self.emit_event(
            AUTO_RUN_UPDATED_EVENT,
            &AutoRunUpdatedPayload {
                instance_id: claim.instance_id,
                project_id: claim.project_id,
                pipeline_id: claim.pipeline_id,
                job_id: claim.job_id,
                job_name: claim.job_name.clone(),
                removed,
                played,
                last_status,
                last_error,
            },
        );
    }

    /// Emit the toast/native-notification event for a played or dropped arm.
    async fn emit_auto_run_notification(
        &self,
        claim: &auto_run::AutoRunClaimRow,
        played: bool,
        web_url: Option<String>,
    ) {
        let project_name: Option<(String,)> = sqlx::query_as(
            "SELECT name_with_namespace FROM projects WHERE id = ? AND instance_id = ?",
        )
        .bind(claim.project_id)
        .bind(claim.instance_id)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();

        self.emit_event(
            AUTO_RUN_NOTIFICATION_EVENT,
            &AutoRunNotificationPayload {
                played,
                job_name: claim.job_name.clone(),
                ref_name: claim.ref_name.clone(),
                project_name: project_name
                    .map(|(n,)| n)
                    .unwrap_or_else(|| format!("project {}", claim.project_id)),
                web_url,
                instance_id: claim.instance_id,
                project_id: claim.project_id,
                pipeline_id: claim.pipeline_id,
            },
        );
    }

    /// Get all GitLab instances from the database.
    async fn get_gitlab_instances(&self) -> Result<Vec<GitLabInstanceRow>, AppError> {
        let instances = sqlx::query_as::<_, GitLabInstanceRow>(
            "SELECT id, url, name, token, session_cookie FROM gitlab_instances ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(instances)
    }

    /// Log a sync operation to the sync_log table.
    pub async fn log_sync_operation(
        &self,
        operation: &str,
        status: &str,
        mr_id: Option<i64>,
        message: Option<String>,
        duration_ms: Option<i64>,
    ) -> Result<(), AppError> {
        // Insert the log entry
        sqlx::query(
            r#"
            INSERT INTO sync_log (operation, status, mr_id, message, duration_ms, timestamp)
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(operation)
        .bind(status)
        .bind(mr_id)
        .bind(&message)
        .bind(duration_ms)
        .bind(now())
        .execute(&self.pool)
        .await?;

        // Prune old log entries (keep only MAX_LOG_ENTRIES)
        sqlx::query(
            r#"
            DELETE FROM sync_log WHERE id NOT IN (
                SELECT id FROM sync_log ORDER BY timestamp DESC LIMIT ?
            )
            "#,
        )
        .bind(MAX_LOG_ENTRIES)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Record a sync metric to the sync_metrics table.
    ///
    /// Errors are returned (not swallowed) so callers can decide to warn or ignore.
    async fn record_metric(
        &self,
        sync_run_id: &str,
        phase: &str,
        instance_id: Option<i64>,
        mr_iid: Option<i64>,
        duration_ms: i64,
        api_calls: u64,
        items_processed: u64,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO sync_metrics (sync_run_id, phase, instance_id, mr_iid, duration_ms, api_calls, items_processed, timestamp)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(sync_run_id)
        .bind(phase)
        .bind(instance_id)
        .bind(mr_iid)
        .bind(duration_ms)
        .bind(api_calls as i64)
        .bind(items_processed as i64)
        .bind(now())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Get recent sync log entries.
    pub async fn get_sync_log(&self, limit: i64) -> Result<Vec<SyncLogEntry>, AppError> {
        let entries = sqlx::query_as::<_, SyncLogEntry>(
            "SELECT id, operation, status, mr_id, message, duration_ms, timestamp FROM sync_log ORDER BY timestamp DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        Ok(entries)
    }

    /// Get the current cache (database) size in bytes.
    ///
    /// Uses SQLite's page_count * page_size to calculate the database file size.
    async fn get_cache_size(&self) -> Result<i64, AppError> {
        let result: (i64, i64) = sqlx::query_as(
            "SELECT page_count, page_size FROM pragma_page_count(), pragma_page_size()",
        )
        .fetch_one(&self.pool)
        .await?;

        Ok(result.0 * result.1)
    }
}

/// Lightweight struct for querying MR ready-to-merge state from the database.
#[derive(Debug, Clone, sqlx::FromRow)]
struct MrReadyState {
    id: i64,
    approval_status: Option<String>,
    approvals_count: Option<i64>,
    approvals_required: Option<i64>,
    head_pipeline_status: Option<String>,
}

/// Lightweight struct for querying pinned pipeline projects from the database.
#[derive(Debug, Clone, sqlx::FromRow)]
struct PinnedPipelineProject {
    project_id: i64,
    name_with_namespace: String,
    #[allow(dead_code)]
    web_url: String,
}

/// Database row for GitLab instance.
#[derive(Debug, Clone, sqlx::FromRow)]
struct GitLabInstanceRow {
    id: i64,
    url: String,
    #[allow(dead_code)]
    name: Option<String>,
    token: Option<String>,
    session_cookie: Option<String>,
}

/// Returns true if the GitLab error message indicates that a fast-forward
/// merge is required but not possible — meaning a rebase will likely unblock
/// the merge. GitLab uses different phrasings across versions so we match
/// substrings rather than the exact string.
fn is_fast_forward_required(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("fast forward") || lower.contains("fast-forward") || lower.contains("ff merge")
}

/// Extract the project path with namespace from a GitLab MR web URL.
///
/// e.g., "https://gitlab.com/group/project/-/merge_requests/1" -> "group/project"
fn extract_project_path(web_url: &str) -> String {
    // Strip the scheme and host, then find everything before /-/merge_requests/
    if let Some(path_start) = web_url.find("://") {
        let after_scheme = &web_url[path_start + 3..];
        // Skip the host portion (find the first '/')
        if let Some(slash_idx) = after_scheme.find('/') {
            let path = &after_scheme[slash_idx + 1..];
            if let Some(mr_idx) = path.find("/-/merge_requests/") {
                return path[..mr_idx].to_string();
            }
        }
    }
    String::new()
}

/// Known binary file extensions to skip during file content caching.
const BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "svg", "ico", "webp", "bmp", "tiff", "mp4", "mp3", "wav", "zip",
    "tar", "gz", "rar", "7z", "exe", "dll", "so", "dylib", "woff", "woff2", "ttf", "eot", "pdf",
    "doc", "docx", "xls", "xlsx", "ppt", "pptx",
];

/// Check if a file path has a known binary extension.
fn is_binary_extension(path: &str) -> bool {
    if let Some(ext) = path.rsplit('.').next() {
        BINARY_EXTENSIONS.contains(&ext.to_lowercase().as_str())
    } else {
        false
    }
}

/// Parse ISO 8601 timestamp to Unix timestamp.
fn parse_iso_timestamp(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = SyncConfig::default();
        assert_eq!(config.interval_secs, DEFAULT_SYNC_INTERVAL_SECS);
        assert_eq!(config.max_mrs_per_sync, 100);
    }

    #[tokio::test(start_paused = true)]
    async fn test_sync_ticker_does_not_burst_after_slow_sync() {
        let mut ticker = sync_ticker(Duration::from_secs(120));
        ticker.tick().await; // first tick at +120s, not immediately
        // Simulate a sync that took longer than two intervals.
        time::advance(Duration::from_secs(300)).await;
        ticker.tick().await; // the delayed tick fires now…
        let after = time::Instant::now();
        ticker.tick().await; // …and the next one waits a full period
        assert!(time::Instant::now() - after >= Duration::from_secs(120));
    }

    /// 2026-11-30 is a Monday.
    fn local(day: u32, hour: u32, min: u32) -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 11, day)
            .unwrap()
            .and_hms_opt(hour, min, 0)
            .unwrap()
    }

    #[test]
    fn test_office_hours() {
        assert!(is_office_hours(local(30, 8, 0))); // Monday morning
        assert!(is_office_hours(local(30, 17, 59)));
        assert!(!is_office_hours(local(30, 18, 0)));
        assert!(!is_office_hours(local(30, 7, 59)));
        assert!(!is_office_hours(local(28, 10, 0))); // Saturday
        assert!(!is_office_hours(local(29, 10, 0))); // Sunday
    }

    #[test]
    fn test_periodic_sync_period() {
        let secs = |focused, interval, at, failures| {
            periodic_sync_period(focused, interval, at, failures).as_secs()
        };
        let workday = local(30, 10, 0);
        let evening = local(30, 22, 0);

        // Focused: the configured interval, any time of day.
        assert_eq!(secs(true, 300, workday, 0), 300);
        assert_eq!(secs(true, 300, evening, 0), 300);
        // Background: 10 min in office hours, 40 min outside them.
        assert_eq!(secs(false, 300, workday, 0), BACKGROUND_SYNC_INTERVAL_SECS);
        assert_eq!(secs(false, 300, evening, 0), OFF_HOURS_SYNC_INTERVAL_SECS);
        // A longer configured interval always wins.
        assert_eq!(secs(false, 900, workday, 0), 900);
        assert_eq!(secs(false, 3600, evening, 0), 3600);
        // Failures retry sooner, backing off up to the regular cadence.
        assert_eq!(secs(false, 300, evening, 1), 120);
        assert_eq!(secs(false, 300, evening, 2), 240);
        assert_eq!(secs(false, 300, evening, 3), 480);
        assert_eq!(secs(false, 300, workday, 4), BACKGROUND_SYNC_INTERVAL_SECS);
        assert_eq!(secs(true, 300, workday, 2), 240);
        assert_eq!(secs(true, 300, workday, 3), 300);
        assert_eq!(secs(false, 300, evening, u32::MAX), OFF_HOURS_SYNC_INTERVAL_SECS);
    }

    #[test]
    fn test_wall_elapsed_counts_real_time() {
        let hours_ago = SystemTime::now() - Duration::from_secs(20 * 3600);
        assert!(wall_elapsed(hours_ago) >= Duration::from_secs(20 * 3600));
        // A clock set backwards reads as stale, never as fresh.
        let future = SystemTime::now() + Duration::from_secs(3600);
        assert_eq!(wall_elapsed(future), Duration::MAX);
    }

    #[test]
    fn test_sync_clock_after_sleep_is_due() {
        let ok: Result<SyncResult, AppError> = Ok(SyncResult::default());
        let failed: Result<SyncResult, AppError> = Err(AppError::internal("offline"));

        let mut clock = SyncClock::after(&ok);
        assert!(!clock.due(true, 300));
        assert!(!clock.due(false, 300));
        assert!(clock.since_clean().is_some());

        // The last sync was 20 hours ago by the wall clock (the machine slept
        // through most of it): both a focus and a background check sync now.
        clock.last_attempt = SystemTime::now() - Duration::from_secs(20 * 3600);
        assert!(clock.due(true, 300));
        assert!(clock.due(false, 300));

        // A failed attempt counts toward the backoff and lifts the cooldown;
        // a clean one resets both.
        clock.record(&failed);
        clock.record(&failed);
        assert_eq!(clock.failures, 2);
        assert_eq!(clock.since_clean(), None);
        clock.record(&ok);
        assert_eq!(clock.failures, 0);
        assert!(clock.since_clean().is_some());
    }

    #[test]
    fn test_pending_manual_sync_coalesces() {
        let pending = PendingManualSync::default();
        assert_eq!(pending.take(), None);

        // Only the first request enqueues a command; the rest merge into it.
        assert!(pending.request(false));
        assert!(!pending.request(false));
        assert_eq!(pending.take(), Some(false));

        // A force request upgrades a pending non-force one…
        assert!(pending.request(false));
        assert!(!pending.request(true));
        // …and a later non-force request does not downgrade it.
        assert!(!pending.request(false));
        assert_eq!(pending.take(), Some(true));

        // Taken: the next request enqueues again (follow-up run).
        assert_eq!(pending.take(), None);
        assert!(pending.request(true));
    }

    #[test]
    fn test_manual_sync_decision_cooldown() {
        let recent = Some(Duration::from_secs(5));
        let old = Some(Duration::from_secs(MANUAL_SYNC_COOLDOWN_SECS));

        assert_eq!(
            manual_sync_decision(false, recent),
            ManualSyncDecision::Cooldown(Duration::from_secs(5))
        );
        assert_eq!(manual_sync_decision(false, old), ManualSyncDecision::Run { force: false });
        // Force bypasses the cooldown.
        assert_eq!(manual_sync_decision(true, recent), ManualSyncDecision::Run { force: true });
        // No clean sync yet (or the last one failed): never throttle a retry.
        assert_eq!(manual_sync_decision(false, None), ManualSyncDecision::Run { force: false });
    }

    /// Records emitted events for assertions.
    #[derive(Default)]
    struct RecordingEmitter(std::sync::Mutex<Vec<(String, serde_json::Value)>>);

    impl EventEmitter for RecordingEmitter {
        fn emit_json(&self, event: &str, payload: serde_json::Value) {
            self.0.lock().unwrap().push((event.to_string(), payload));
        }
    }

    impl RecordingEmitter {
        /// sync-progress payloads with the given phase.
        fn phases(&self, phase: &str) -> Vec<serde_json::Value> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|(e, p)| e == SYNC_PROGRESS_EVENT && p["phase"] == phase)
                .map(|(_, p)| p.clone())
                .collect()
        }

        async fn wait_for_completions(&self, n: usize) {
            let wait = async {
                while self.phases("complete").len() + self.phases("failed").len() < n {
                    time::sleep(Duration::from_millis(20)).await;
                }
            };
            time::timeout(Duration::from_secs(30), wait).await.expect("sync completion");
            // Give the loop a moment to (wrongly) start anything extra.
            time::sleep(Duration::from_millis(300)).await;
        }
    }

    // Repeated manual triggers coalesce, are answered from the cooldown with a
    // synthetic completion, and a force request is never lost. No instances
    // are configured, so the real syncs do no network I/O.
    #[tokio::test]
    async fn test_manual_triggers_coalesce_and_cool_down() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::initialize(&dir.path().join("test.db")).await.unwrap();
        let emitter = Arc::new(RecordingEmitter::default());
        let handle = SyncEngine::start_background(pool, SyncConfig::default(), emitter.clone());

        // Initial sync.
        emitter.wait_for_completions(1).await;
        assert_eq!(emitter.phases("starting").len(), 1);
        assert_eq!(emitter.phases("complete").len(), 1);

        // Mashing refresh right after a clean sync: one skipped completion,
        // no new sync.
        for _ in 0..5 {
            handle.trigger_sync().await.unwrap();
        }
        emitter.wait_for_completions(2).await;
        assert_eq!(emitter.phases("starting").len(), 1);
        let completes = emitter.phases("complete");
        assert_eq!(completes.len(), 2);
        let skipped = &completes[1];
        assert!(skipped["message"].as_str().unwrap().starts_with("Sync skipped"));
        assert!(skipped["processed"].is_null());
        assert_eq!(skipped["is_error"], false);

        // Non-force then force while queued: the pending run becomes force,
        // bypasses the cooldown, and runs once.
        handle.trigger_sync_force(false).await.unwrap();
        handle.trigger_sync_force(true).await.unwrap();
        handle.trigger_sync_force(true).await.unwrap();
        emitter.wait_for_completions(3).await;
        assert_eq!(emitter.phases("starting").len(), 2);
        assert_eq!(emitter.phases("complete").len(), 3);
    }

    #[test]
    fn test_parse_iso_timestamp() {
        let ts = parse_iso_timestamp("2024-01-15T10:30:00Z");
        assert!(ts > 0);

        let ts2 = parse_iso_timestamp("2024-01-15T10:30:00+00:00");
        assert_eq!(ts, ts2);

        // Invalid timestamp should return 0
        let ts_invalid = parse_iso_timestamp("invalid");
        assert_eq!(ts_invalid, 0);
    }

    #[test]
    fn test_extract_project_path() {
        assert_eq!(
            extract_project_path("https://gitlab.com/group/project/-/merge_requests/1"),
            "group/project"
        );
        assert_eq!(
            extract_project_path("https://gitlab.com/group/subgroup/project/-/merge_requests/42"),
            "group/subgroup/project"
        );
        assert_eq!(
            extract_project_path("https://self-hosted.example.com/team/repo/-/merge_requests/100"),
            "team/repo"
        );
        assert_eq!(extract_project_path("invalid-url"), "");
    }

    #[test]
    fn test_sync_status_initial() {
        let status = SyncStatus::default();

        assert!(!status.is_syncing);
        assert!(status.last_sync_time.is_none());
    }

    /// Insert one opened MR and return (instance_id, mr_id).
    async fn seed_opened_mr(pool: &DbPool) -> (i64, i64) {
        let instance_id: i64 = sqlx::query_scalar(
            "INSERT INTO gitlab_instances (url, name) VALUES ('https://gitlab.com', 'GitLab') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap();

        sqlx::query(
            r#"
            INSERT INTO merge_requests (
                id, instance_id, iid, project_id, title, author_username,
                source_branch, target_branch, state, web_url, created_at, updated_at,
                assigned_to_me
            ) VALUES (1, ?, 100, 1000, 'Renovate: bump deps', 'renovate-bot',
                      'renovate/deps', 'main', 'opened',
                      'https://gitlab.com/p/-/merge_requests/100', 0, 0, 1)
            "#,
        )
        .bind(instance_id)
        .execute(pool)
        .await
        .unwrap();

        (instance_id, 1)
    }

    async fn mr_state(pool: &DbPool, mr_id: i64) -> String {
        sqlx::query_scalar("SELECT state FROM merge_requests WHERE id = ?")
            .bind(mr_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    // An incomplete fetch (a scope failed or results were truncated) must NOT
    // soft-purge: a missing opened MR may simply not have been fetched. This is
    // the regression that made bot-assigned MRs flicker between merged/opened.
    #[tokio::test]
    async fn test_incomplete_fetch_does_not_soft_purge() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::initialize(&dir.path().join("test.db")).await.unwrap();
        let (instance_id, mr_id) = seed_opened_mr(&pool).await;

        let engine = SyncEngine::new(pool.clone(), Arc::new(crate::services::sync_events::NoopEmitter));

        // MR not in the synced set, but fetch was incomplete → must stay opened.
        engine
            .purge_closed_mrs(instance_id, &[], false)
            .await
            .unwrap();

        assert_eq!(mr_state(&pool, mr_id).await, "opened");
    }

    // A complete fetch that didn't return a cached opened MR means it really
    // merged/closed — soft-purge should mark it merged.
    #[tokio::test]
    async fn test_complete_fetch_soft_purges_missing_mr() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::initialize(&dir.path().join("test.db")).await.unwrap();
        let (instance_id, mr_id) = seed_opened_mr(&pool).await;

        let engine = SyncEngine::new(pool.clone(), Arc::new(crate::services::sync_events::NoopEmitter));

        // MR absent from a complete fetch → genuinely gone → soft-purged.
        engine
            .purge_closed_mrs(instance_id, &[], true)
            .await
            .unwrap();

        assert_eq!(mr_state(&pool, mr_id).await, "merged");
    }

    // A sync that fetched a note before its queued edit/delete went out must
    // not bring the old version back.
    #[tokio::test]
    async fn test_upsert_discussions_respects_queued_edits_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::initialize(&dir.path().join("test.db")).await.unwrap();
        let (_, mr_id) = seed_opened_mr(&pool).await;
        let engine = SyncEngine::new(pool.clone(), Arc::new(crate::services::sync_events::NoopEmitter));

        let note = |id: i64| {
            serde_json::json!({
                "id": id, "body": "fetched", "author": { "id": 1, "username": "me", "name": "me" },
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "system": false, "resolvable": true, "resolved": false, "position": null,
            })
        };
        let discussions: Vec<GitLabDiscussion> =
            serde_json::from_value(serde_json::json!([{ "id": "d", "notes": [note(1), note(2), note(3)] }]))
                .unwrap();
        for input in [
            sync_queue::edit_comment_input(mr_id, 1, 1, 1, "first edit").unwrap(),
            sync_queue::edit_comment_input(mr_id, 1, 1, 1, "edited").unwrap(),
            sync_queue::delete_comment_input(mr_id, 1, 1, 2).unwrap(),
        ] {
            sync_queue::enqueue_action(&pool, input).await.unwrap();
        }

        let shown = || async {
            sqlx::query_as::<_, (i64, String)>("SELECT id, body FROM comments ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap()
        };
        // Both for a note that is new here and for one that is already cached.
        for _ in 0..2 {
            engine.upsert_discussions(mr_id, &discussions).await.unwrap();
            assert_eq!(shown().await, [(1, "edited".to_string()), (3, "fetched".to_string())]);
        }

        // Nothing queued anymore: GitLab's version is the truth again.
        sqlx::query("UPDATE sync_queue SET status = 'failed'").execute(&pool).await.unwrap();
        engine.upsert_discussions(mr_id, &discussions).await.unwrap();
        assert_eq!(shown().await.len(), 3);
        assert_eq!(shown().await[0].1, "fetched");
    }
}
