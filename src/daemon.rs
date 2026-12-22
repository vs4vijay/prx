//! The daemon core (DEV-PLAN §9): single-instance guard (A16), detached
//! lifecycle commands (start/stop/status/logs), the scheduler loop with
//! per-repo poll intervals + ±10% jitter (A7), and the global FIFO work
//! queue (D6). All state and GitHub writes flow through here (A4).
//!
//! Concurrency model: `Shared` owns the state-file truth behind one tokio
//! mutex. A review job holds that mutex for the whole pipeline run —
//! serialized, race-free, and the reason a daemon restart cannot duplicate a
//! review (`last_reviewed_sha` plus the PollUnchanged path keep reviewed PRs
//! asleep). `max_concurrent_reviews` (D6) caps concurrently *running* jobs;
//! the state mutex may further serialize their state-touching sections, so
//! the config value is an upper bound, never exceeded.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use rand::RngExt;
use thiserror::Error;
use tokio::sync::{watch, Notify, Semaphore};

use crate::agent::EngineAdapter;
use crate::browser::{self, Opener, SystemOpener};
use crate::config::{self, Config, ConfigError, EffectiveRepo, ReviewMode};
use crate::effects::EffectsDeps;
use crate::github::GhCli;
use crate::health::{self, HealthThresholds, RepoPollHealth};
use crate::history;
use crate::ipc::{ConfigErrorInfo, ConfigRevision};
use crate::machine;
use crate::notify::{CommandNotifier, Notifier, NotifyError, TierBehavior, TierTable};
use crate::paths;
use crate::pause::{self, EnqueueOrigin};
use crate::review;
use crate::review::ReviewOverrides;
use crate::state::{StateFile, StateStore, Verdict};
use crate::status;

/// History retention window in days, compacted on daemon start (A17).
const HISTORY_RETENTION_DAYS: u64 = 90;

/// D3 (banner dedup): how long a menubar announcement keeps the daemon's own
/// desktop banners suppressed. The menubar polls every 10 s, so 90 s ≈ 9
/// missed polls — a generous margin over normal polling gaps, while a quit
/// menubar is noticed within about a minute and a half.
const MENUBAR_LIVENESS_WINDOW: Duration = Duration::from_secs(90);

// ------------------------------------------------- banner dedup (D3)

/// The client-liveness cell (D3): when an authenticated IPC request last
/// carried `X-Prx-Client: menubar/…`. `Shared` records into it (auth middleware); the
/// daemon's suppressing notifier reads it before delegating a banner — hence
/// the `Arc`, shared by both owners.
#[derive(Debug, Default)]
struct MenubarLiveness(std::sync::Mutex<Option<Instant>>);

impl MenubarLiveness {
    fn note_seen(&self) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
    }

    fn recently_seen(&self, window: Duration) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some_and(|seen| seen.elapsed() <= window)
    }
}

/// Defers the daemon's own desktop banners to a live menubar (D3): the
/// menubar raises the same banner from its `/history` delta, so while a
/// menubar client announced itself within [`MENUBAR_LIVENESS_WINDOW`], the
/// notification is skipped with a debug log. Adds suppression only — the
/// tier table's `banner: false` short-circuit stays authoritative inside the
/// inner notifier, and an absent or stale client delegates unchanged.
pub struct MenubarDeferringNotifier<N> {
    inner: N,
    liveness: Arc<MenubarLiveness>,
}

impl<N> MenubarDeferringNotifier<N> {
    /// Wrap `inner` with a fresh liveness cell. [`Shared::new`] re-reads
    /// that cell, so client announcements recorded through `Shared` are the
    /// same ones this wrapper checks.
    pub fn wrapping(inner: N) -> Self {
        Self {
            inner,
            liveness: Arc::new(MenubarLiveness::default()),
        }
    }
}

impl<N: Notifier> Notifier for MenubarDeferringNotifier<N> {
    async fn notify(
        &self,
        title: &str,
        body: &str,
        behavior: &TierBehavior,
    ) -> Result<(), NotifyError> {
        if self.liveness.recently_seen(MENUBAR_LIVENESS_WINDOW) {
            tracing::debug!("menubar is live; suppressing daemon banner \"{title}: {body}\"");
            return Ok(());
        }
        self.inner.notify(title, body, behavior).await
    }
}

// ------------------------------------------------------------- dependencies

/// Everything the daemon needs to poll, review, and notify — except the
/// config-derived settings, which live behind [`Shared::live`] so the
/// reload path (D1) can swap them. Concrete types: the fixture binaries
/// (`GhCli::with_binary`, the configured agent command) are the test seams —
/// the `Gh`/`AgentAdapter`/`Notifier` traits stay async-fn-in-trait and are
/// not dyn-compatible.
pub struct Deps {
    pub gh: GhCli,
    pub adapter: EngineAdapter,
    /// D3: the real notifier wrapped in menubar-liveness suppression. The
    /// in-process `prx status` path builds its own bare `CommandNotifier`
    /// and never sees this wrapper.
    pub notifier: MenubarDeferringNotifier<CommandNotifier>,
    /// The config file the live-reload task watches (D1). `None` disables
    /// reloading: the startup config stays live for the daemon's lifetime.
    pub config_path: Option<PathBuf>,
    pub store: StateStore,
    pub history_path: PathBuf,
    pub data_dir: PathBuf,
    /// Spawns the browser for verdict-triggered auto-open (design D9).
    /// Production: [`SystemOpener`]; tests inject a spy.
    pub opener: Arc<dyn Opener + Send + Sync>,
}

impl Deps {
    /// Build the production dependency set, watching `config_path`.
    pub fn production(config_path: PathBuf, data_dir: PathBuf) -> Deps {
        Deps {
            gh: GhCli::new(),
            adapter: EngineAdapter::default(),
            notifier: MenubarDeferringNotifier::wrapping(CommandNotifier),
            config_path: Some(config_path),
            store: StateStore::new(paths::state_file()),
            history_path: paths::history_file(),
            data_dir,
            opener: Arc::new(SystemOpener),
        }
    }
}

// ------------------------------------------------------------- live config

/// The config-derived settings the daemon runs on. Immutable once built:
/// a reload (D1) builds a fresh one and swaps the `Arc`, so readers holding
/// the previous snapshot finish their work on a consistent view.
#[derive(Debug, Clone)]
pub struct LiveConfig {
    /// The validated config as parsed (raw view for later config routes).
    pub config: Config,
    /// The watched-repo set, fully merged (defaults ← org ← repo).
    pub repos: Vec<EffectiveRepo>,
    pub tiers: TierTable,
}

impl LiveConfig {
    /// Validate `config` and derive the live view. Errors leave nothing
    /// half-applied: callers only swap on `Ok`.
    pub fn from_config(config: Config) -> Result<LiveConfig, ConfigError> {
        config.validate()?;
        let repos = config.effective_repos()?;
        Ok(LiveConfig {
            tiers: config.notification_tiers.clone(),
            repos,
            config,
        })
    }

    pub fn repo(&self, name: &str) -> Option<&EffectiveRepo> {
        self.repos.iter().find(|r| r.name == name)
    }
}

/// What one applied reload changed in the watched-repo set (D1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReloadSummary {
    /// Repos that entered the poll rotation.
    pub added: Vec<String>,
    /// Repos dropped from scheduling (state records retained, unlisted).
    pub removed: Vec<String>,
    /// Queued (not yet running) review keys discarded with removed repos.
    pub discarded: Vec<String>,
    /// The applied config differs from the one it replaced, so the config
    /// revision went up. `false` for a re-apply of identical content.
    pub config_changed: bool,
}

impl ReloadSummary {
    pub fn is_noop(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.discarded.is_empty()
    }
}

/// What the reload watcher last saw on disk: content hash, or unreadable.
/// Remembered even when the content was rejected, so a broken file is
/// reported once rather than re-parsed (and re-logged) every second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigFingerprint {
    Content(u64),
    Unreadable,
}

/// What one look at the config file did (`POST /config/reload`, the
/// watcher, review-now).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigCheck {
    /// The daemon runs without a config file (tests / embedded use).
    NoFile,
    /// The content is the one already processed and it is running.
    Unchanged,
    /// New content was validated and applied.
    Applied(ReloadSummary),
    /// The file fails to read, parse, or validate (now or since its last
    /// change): the last-good config keeps running. The message is the
    /// error, as in `config_error`.
    Rejected(String),
}

/// The review concurrency cap `live` asks for: the largest
/// `max_concurrent_reviews` among defaults and every watched repo, at
/// least 1. Sized once at daemon start (the semaphore cannot shrink).
fn concurrency_cap(live: &LiveConfig) -> usize {
    live.config
        .defaults
        .max_concurrent_reviews
        .max(
            live.repos
                .iter()
                .map(|r| r.max_concurrent_reviews)
                .max()
                .unwrap_or(1),
        )
        .max(1) as usize
}

/// Config keys whose new value in `live` applies only after a daemon
/// restart, given the cap the daemon started with.
fn restart_required_for(live: &LiveConfig, running_cap: usize) -> Vec<String> {
    if concurrency_cap(live) != running_cap {
        vec!["max_concurrent_reviews".to_string()]
    } else {
        Vec::new()
    }
}

/// Change detection only (not security): exact for any edit, independent of
/// mtime granularity (D1).
fn content_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Why a config write over IPC (D5) did not happen.
#[derive(Debug, Error)]
pub enum ConfigWriteError {
    /// The daemon runs without a config file (tests / embedded use).
    #[error("this daemon has no config file to write")]
    NoConfigFile,
    /// Parse or validation failure: nothing was written or applied.
    #[error("{0}")]
    Invalid(#[source] ConfigError),
    /// Validated, but persisting failed: nothing was applied.
    #[error("{0}")]
    Persist(#[source] ConfigError),
}

// ------------------------------------------------------------ shared state

/// One queued review. `due` is the FIFO key: the queue pops
/// oldest-due-first (D6); ties keep insertion order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub key: String,
    pub repo: String,
    pub due: DateTime<Utc>,
    /// A22: forced jobs bypass the cooldown re-check at execution time.
    pub force: bool,
    /// D1/D10: this run's per-run options (engine, post, extra prompt).
    /// They live in the in-memory queue alone — never in state, history, or
    /// config — so they are ephemeral by construction.
    pub overrides: ReviewOverrides,
    /// The human confirmed this single-PR review past its pre-flight
    /// warnings (`POST /review` with `confirm: true`): it may run on a
    /// `draft` / `config`-skipped PR and past the diff cap.
    pub confirmed: bool,
}

#[derive(Debug, Default)]
struct Runtime {
    queued: Vec<Job>,
    in_flight: HashSet<String>,
    /// Last successful poll per repo (reported by `GET /status`).
    last_poll: BTreeMap<String, DateTime<Utc>>,
    /// Next scheduled poll per repo (interval ± jitter, A7).
    next_poll: BTreeMap<String, DateTime<Utc>>,
    /// D11: next review-enqueue tick per repo with an effective `schedule`
    /// (repos on the interval cadence have no entry).
    next_review_tick: BTreeMap<String, DateTime<Utc>>,
    /// Poll successes and failures per repo (`/status` `poll_health`).
    poll_health: BTreeMap<String, RepoPollHealth>,
}

/// Tunables for the scheduler loop. `Default` is the production shape; tests
/// shrink the tick and scale the configured poll intervals down.
#[derive(Debug, Clone, Copy)]
pub struct SchedulerOptions {
    /// Wakeup cadence. The daemon never busy-loops: tokio::select over this
    /// tick, poll requests, and shutdown.
    pub tick: Duration,
    /// A7: apply ±10% jitter to per-repo poll intervals.
    pub jitter: bool,
    /// Poll every repo once immediately on startup (A8: PRs accumulated
    /// while the daemon was down are handled by creation-time cooldowns).
    pub startup_poll: bool,
    /// Test hook: multiplies configured poll intervals (kept ≥ 1s).
    pub interval_scale: f64,
    /// D1: how often the reload task hashes the config file.
    pub config_check: Duration,
    /// The scheduler's clock (poll timestamps, cooldown due-checks, and
    /// D11 schedule ticks). Test hook: shift it to reach a cron tick
    /// without waiting for wall time.
    pub clock: fn() -> DateTime<Utc>,
    /// When failing polls become a warning and a restart is recommended.
    /// Test hook: shrink the restart periods.
    pub health: HealthThresholds,
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        SchedulerOptions {
            tick: Duration::from_secs(20),
            jitter: true,
            startup_poll: true,
            interval_scale: 1.0,
            config_check: Duration::from_secs(1),
            clock: Utc::now,
            health: HealthThresholds::default(),
        }
    }
}

/// The shared daemon state: the state-file truth (A4: every state write
/// flows through this one owner), the work queue, and a read cache so
/// `GET /status` stays responsive while a review holds the state lock.
pub struct Shared {
    pub deps: Deps,
    /// Per-start IPC bearer token (A4).
    pub token: String,
    pub pid: u32,
    pub started_at: Instant,
    pub max_concurrent: usize,
    pub options: SchedulerOptions,
    state: tokio::sync::Mutex<StateFile>,
    state_cache: watch::Sender<StateFile>,
    runtime: tokio::sync::Mutex<Runtime>,
    /// Wakes the drainer when a job is enqueued or a running job finished.
    pub work_available: Notify,
    /// Wakes the scheduler for an immediate poll of all repos (/review-now).
    pub poll_requested: Notify,
    /// D3 (banner dedup): shared with the daemon's suppressing notifier —
    /// the auth middleware records client announcements here, the notifier
    /// reads them (see [`MenubarLiveness`]).
    menubar_liveness: Arc<MenubarLiveness>,
    pub semaphore: Arc<Semaphore>,
    /// The live config (D1): swapped whole by [`Shared::apply_config`],
    /// read via [`Shared::live`]. Never held across an await.
    live: std::sync::RwLock<Arc<LiveConfig>>,
    /// D2: why the config file on disk is not the one running, if it isn't.
    config_error: std::sync::Mutex<Option<ConfigErrorInfo>>,
    /// D1: the last config-file fingerprint the watcher processed. The
    /// async lock also serializes concurrent checks (1 s tick vs review-now).
    config_seen: tokio::sync::Mutex<Option<ConfigFingerprint>>,
    /// Wakes the scheduler after a reload so added repos are polled now
    /// rather than on the next tick.
    config_applied: Notify,
    /// The config revision (starts at 1, +1 per applied config that differs
    /// from the running one) and when that config was applied. Clients
    /// compare revisions to notice a change they did not make.
    config_revision: std::sync::Mutex<(u64, DateTime<Utc>)>,
    /// D9/D12: gh-authenticated logins resolved by Block/Unblock, keyed by
    /// the identity's credential reference (`None` = gh's own account).
    /// Fills in the status payload's identity login when config sets none.
    gh_logins: std::sync::Mutex<BTreeMap<Option<String>, String>>,
    /// Design B4: PR keys with a brief generation running (on-demand or
    /// right after a review). A second request for the same key is refused.
    briefs_in_flight: std::sync::Mutex<HashSet<String>>,
    /// The last brief failure per PR key (`/status` `brief_error`), cleared
    /// when the next brief run for that PR starts.
    brief_errors: std::sync::Mutex<BTreeMap<String, String>>,
    /// Design B4: on-demand brief runs share these slots — apart from the
    /// review slots — so a burst of Regenerate clicks cannot fan out agents.
    pub brief_semaphore: Arc<Semaphore>,
    /// Set once poll health recommends a restart ([`health::restart_recommended`]);
    /// `run_foreground` waits on [`Shared::restart_requested`] when supervised.
    restart_flag: std::sync::atomic::AtomicBool,
    restart_requested: Notify,
}

/// Concurrent on-demand brief runs (design B4).
pub const BRIEF_CONCURRENCY: usize = 2;

/// Why a brief request was refused (design B4; `POST /brief`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BriefRequestError {
    #[error("{0} is not tracked")]
    UnknownPr(String),
    #[error("review mode is off for {0}; briefs are not generated")]
    RepoOff(String),
    #[error("briefs are disabled for {0} (brief.enabled: false)")]
    Disabled(String),
    #[error("a brief for {0} is already being written")]
    InProgress(String),
}

impl Shared {
    fn new(deps: Deps, config: Config, token: String, options: SchedulerOptions) -> Result<Shared> {
        let live = LiveConfig::from_config(config).context("configuration is invalid")?;
        let state = deps.store.load().context("failed to load PR state")?;
        // The notifier wrapper and this Shared must observe the same
        // announcements: one liveness cell, two owners.
        let menubar_liveness = deps.notifier.liveness.clone();
        // The concurrency cap is sized once at startup; a reload that
        // changes max_concurrent_reviews applies on the next daemon start
        // (reported as `restart_required` until then).
        let cap = concurrency_cap(&live);
        Ok(Shared {
            semaphore: Arc::new(Semaphore::new(cap)),
            max_concurrent: cap,
            deps,
            token,
            pid: std::process::id(),
            started_at: Instant::now(),
            options,
            state_cache: watch::channel(state.clone()).0,
            state: tokio::sync::Mutex::new(state),
            runtime: tokio::sync::Mutex::new(Runtime::default()),
            work_available: Notify::new(),
            poll_requested: Notify::new(),
            menubar_liveness,
            live: std::sync::RwLock::new(Arc::new(live)),
            config_error: std::sync::Mutex::new(None),
            // Unknown until the first check, which re-applies the file once
            // (a no-op reconcile when it still matches the startup config).
            config_seen: tokio::sync::Mutex::new(None),
            config_applied: Notify::new(),
            config_revision: std::sync::Mutex::new((1, Utc::now())),
            gh_logins: std::sync::Mutex::new(BTreeMap::new()),
            briefs_in_flight: std::sync::Mutex::new(HashSet::new()),
            brief_errors: std::sync::Mutex::new(BTreeMap::new()),
            brief_semaphore: Arc::new(Semaphore::new(BRIEF_CONCURRENCY)),
            restart_flag: std::sync::atomic::AtomicBool::new(false),
            restart_requested: Notify::new(),
        })
    }

    /// Design B4: mark `key`'s brief as running; `false` when one already
    /// is.
    fn try_begin_brief(&self, key: &str) -> bool {
        let begun = self
            .briefs_in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key.to_string());
        if begun {
            self.brief_errors
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(key);
        }
        begun
    }

    /// End `key`'s brief run, remembering its failure (when it stored no
    /// brief) for `/status`.
    fn end_brief(&self, key: &str, error: Option<String>) {
        if let Some(error) = error {
            self.brief_errors
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(key.to_string(), error);
        }
        self.briefs_in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(key);
    }

    /// The last brief failure for `key`, until its next brief run starts.
    pub fn brief_error(&self, key: &str) -> Option<String> {
        self.brief_errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .cloned()
    }

    /// Design B4: whether a brief for `key` is running (`brief_pending`).
    pub fn brief_pending(&self, key: &str) -> bool {
        self.briefs_in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(key)
    }

    /// `POST /brief` (design B2/B4): validate, mark in flight, and generate
    /// the PR's brief in the background. Never writes to GitHub. Returns
    /// once the run is accepted; the result lands in state (and `/status`)
    /// when it finishes, and a failure keeps the previous brief.
    pub fn request_brief(
        self: &Arc<Self>,
        repo_name: &str,
        number: u64,
    ) -> Result<(), BriefRequestError> {
        let live = self.live();
        let key = crate::state::PrRecord::key_for(repo_name, number);
        let Some(repo) = live.repo(repo_name).cloned() else {
            return Err(BriefRequestError::UnknownPr(key));
        };
        if repo.review_mode == ReviewMode::Off {
            return Err(BriefRequestError::RepoOff(repo.name.clone()));
        }
        if !repo.brief.enabled {
            return Err(BriefRequestError::Disabled(repo.name.clone()));
        }
        let Some(rec) = self.snapshot().prs.get(&key).cloned() else {
            return Err(BriefRequestError::UnknownPr(key));
        };
        let key = key.as_str();
        if !self.try_begin_brief(key) {
            return Err(BriefRequestError::InProgress(key.to_string()));
        }
        let shared = self.clone();
        let key = key.to_string();
        tokio::spawn(async move {
            let error = match shared.brief_semaphore.clone().acquire_owned().await {
                Ok(_permit) => {
                    let request = review::BriefRequest::standalone(&rec, Utc::now());
                    run_brief(&shared, &live, &repo, &request).await
                }
                Err(_) => Some("the daemon is shutting down".to_string()),
            };
            shared.end_brief(&key, error);
        });
        Ok(())
    }

    /// The config currently in force. Cheap (an `Arc` clone); hold the
    /// snapshot for one unit of work so it sees one consistent config.
    pub fn live(&self) -> Arc<LiveConfig> {
        self.live
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// D2: the last config-file reload failure, cleared by the next
    /// successful apply.
    pub fn config_error(&self) -> Option<ConfigErrorInfo> {
        self.config_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The running config's revision, when it was applied, and the keys
    /// that wait for a daemon restart (the payload fields of `/status`,
    /// `/config`, and config writes).
    pub fn config_revision(&self) -> ConfigRevision {
        let (revision, loaded_at) = *self
            .config_revision
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ConfigRevision {
            config_revision: Some(revision),
            config_loaded_at: Some(loaded_at),
            restart_required: restart_required_for(&self.live(), self.max_concurrent),
        }
    }

    fn set_config_error(&self, error: Option<ConfigErrorInfo>) {
        *self
            .config_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = error;
    }

    /// The reload path (D1), shared by the file watcher and future config
    /// writers: validate `config`, swap it in, and reconcile the scheduler.
    /// On error nothing changes — the previous config keeps running.
    ///
    /// Reconcile: repos new to the set enter the rotation (no `next_poll`
    /// yet, so the next scheduler pass polls them; the scheduler is woken
    /// for that); removed repos leave the rotation, their queued reviews are
    /// discarded (in-flight ones finish), and their state records stay in
    /// `state.json` but drop out of status; a changed poll interval, and a
    /// switch from mode `off` back to an active mode, poll the repo now.
    /// A config that differs from the running one bumps the revision.
    pub async fn apply_config(&self, config: Config) -> Result<ReloadSummary, ConfigError> {
        self.swap_config(config, true).await
    }

    /// Decision "review mode applies in memory when the config file is
    /// broken": apply `config` (the last-good config with one change) live
    /// WITHOUT writing the file. The watcher's fingerprint is untouched, so
    /// the 1 s hash-poll does not re-read the unchanged broken file and
    /// cannot revert the change; `config_error` stays set. Once the file is
    /// fixed (its hash changes) the fixed file is applied and wins — the
    /// in-memory change is lost then, as it is on restart.
    pub async fn apply_config_unpersisted(
        &self,
        config: Config,
    ) -> Result<ReloadSummary, ConfigError> {
        let _seen = self.config_seen.lock().await;
        self.swap_config(config, false).await
    }

    async fn swap_config(
        &self,
        config: Config,
        clear_error: bool,
    ) -> Result<ReloadSummary, ConfigError> {
        let next = Arc::new(LiveConfig::from_config(config)?);
        let mut summary = ReloadSummary::default();
        let now = Utc::now();
        {
            // Swap under the runtime lock: anything that checks the live
            // repo set while holding it sees either the old set with the
            // old runtime, or the new set with the reconciled runtime.
            let mut rt = self.runtime.lock().await;
            let prev = std::mem::replace(
                &mut *self
                    .live
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
                next.clone(),
            );
            for repo in &next.repos {
                match prev.repo(&repo.name) {
                    None => summary.added.push(repo.name.clone()),
                    Some(old) => {
                        if reschedules_now(old, repo) {
                            rt.next_poll.remove(&repo.name);
                        }
                        // D11: a changed schedule re-derives its next tick.
                        if old.schedule != repo.schedule {
                            rt.next_review_tick.remove(&repo.name);
                        }
                    }
                }
            }
            for repo in &prev.repos {
                if next.repo(&repo.name).is_none() {
                    summary.removed.push(repo.name.clone());
                    rt.next_poll.remove(&repo.name);
                    rt.last_poll.remove(&repo.name);
                    rt.next_review_tick.remove(&repo.name);
                }
            }
            // Queued reviews of removed repos — and of repos now in mode
            // `off` (D3: stop reviewing immediately) — are discarded.
            rt.queued.retain(|job| {
                let keep = next
                    .repo(&job.repo)
                    .is_some_and(|repo| repo.review_mode != ReviewMode::Off);
                if !keep {
                    summary.discarded.push(job.key.clone());
                }
                keep
            });
            if prev.config != next.config {
                summary.config_changed = true;
                let mut revision = self
                    .config_revision
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *revision = (revision.0 + 1, now);
            }
        }
        if clear_error {
            self.set_config_error(None);
        }
        self.config_applied.notify_one();
        Ok(summary)
    }

    /// D1/D2: re-read the config file if its content changed since the last
    /// check and apply it; a failed read/parse/validate keeps the last-good
    /// config running and records `config_error` until a good read. The
    /// watcher runs this every second; `POST /config/reload` runs it on
    /// demand and reports the outcome.
    pub async fn check_config_file(&self) -> ConfigCheck {
        let Some(path) = self.deps.config_path.as_deref() else {
            return ConfigCheck::NoFile;
        };
        let mut seen = self.config_seen.lock().await;
        let read = std::fs::read(path);
        let fingerprint = match &read {
            Ok(bytes) => ConfigFingerprint::Content(content_hash(bytes)),
            Err(_) => ConfigFingerprint::Unreadable,
        };
        if *seen == Some(fingerprint) {
            // Already processed: still broken if it was rejected then.
            return match self.config_error() {
                Some(error) => ConfigCheck::Rejected(error.message),
                None => ConfigCheck::Unchanged,
            };
        }
        *seen = Some(fingerprint);

        let parsed = match read {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|e| ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                })
                .and_then(|raw| Config::parse(&raw, path)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(ConfigError::NotFound(path.to_path_buf()))
            }
            Err(source) => Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }),
        };
        let applied = match parsed {
            Ok(config) => self.apply_config(config).await,
            Err(e) => Err(e),
        };
        match applied {
            Ok(summary) => {
                if summary.is_noop() {
                    tracing::debug!(
                        "config re-read (changed: {}); no repo changes",
                        summary.config_changed
                    );
                } else {
                    tracing::info!(
                        "config reloaded: added {:?}, removed {:?}, discarded {} queued review(s)",
                        summary.added,
                        summary.removed,
                        summary.discarded.len()
                    );
                }
                if summary.config_changed {
                    ConfigCheck::Applied(summary)
                } else {
                    ConfigCheck::Unchanged
                }
            }
            Err(e) => {
                tracing::warn!("config reload failed; keeping the last-good config: {e}");
                let message = e.to_string();
                self.set_config_error(Some(ConfigErrorInfo {
                    message: message.clone(),
                    at: Utc::now(),
                }));
                ConfigCheck::Rejected(message)
            }
        }
    }

    /// D5: the validated config write behind `PUT /config` and
    /// `POST /review-mode`. Validates `config` in full first — on error
    /// nothing is written and nothing changes — then persists atomically
    /// (0600 temp file + rename) and hot-applies through [`apply_config`],
    /// the same path the reload watcher uses. `text` is the exact file
    /// content to write (a raw-YAML submission keeps its comments); `None`
    /// serializes `config`. The watcher's fingerprint is updated under its
    /// lock, so it sees the written file as already applied.
    ///
    /// [`apply_config`]: Shared::apply_config
    pub async fn write_config(
        &self,
        config: Config,
        text: Option<String>,
    ) -> Result<ReloadSummary, ConfigWriteError> {
        let path = self
            .deps
            .config_path
            .as_deref()
            .ok_or(ConfigWriteError::NoConfigFile)?;
        LiveConfig::from_config(config.clone()).map_err(ConfigWriteError::Invalid)?;
        let text = match text {
            Some(text) => text,
            None => serde_yaml::to_string(&config).map_err(|e| {
                ConfigWriteError::Persist(ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                })
            })?,
        };
        let mut seen = self.config_seen.lock().await;
        config::write_atomic(path, text.as_bytes()).map_err(ConfigWriteError::Persist)?;
        *seen = Some(ConfigFingerprint::Content(content_hash(text.as_bytes())));
        // Validated above; a failure here would mean validation is not
        // deterministic — surface it rather than pretend it applied.
        let summary = self
            .apply_config(config)
            .await
            .map_err(ConfigWriteError::Invalid)?;
        tracing::info!(
            "config written over IPC: added {:?}, removed {:?}, discarded {} queued review(s)",
            summary.added,
            summary.removed,
            summary.discarded.len()
        );
        Ok(summary)
    }

    /// The config file as it is on disk right now (the base for focused
    /// edits like `POST /review-mode`, so external edits the watcher has
    /// not applied yet are not overwritten by the running config).
    pub fn load_config_file(&self) -> Result<Config, ConfigWriteError> {
        let path = self
            .deps
            .config_path
            .as_deref()
            .ok_or(ConfigWriteError::NoConfigFile)?;
        let config = Config::load(path).map_err(ConfigWriteError::Invalid)?;
        config.validate().map_err(ConfigWriteError::Invalid)?;
        Ok(config)
    }

    /// D12: the gh-authenticated login previously resolved for this
    /// credential reference, if any.
    pub fn cached_gh_login(&self, credential: Option<&str>) -> Option<String> {
        self.gh_logins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&credential.map(str::to_string))
            .cloned()
    }

    pub fn remember_gh_login(&self, credential: Option<&str>, login: &str) {
        self.gh_logins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(credential.map(str::to_string), login.to_string());
    }

    /// Point-in-time copy of the state truth. Readers that must not block on
    /// an in-flight review (only `GET /status`) use this cache; everything
    /// that mutates takes [`Shared::lock_state`].
    pub fn snapshot(&self) -> StateFile {
        self.state_cache.borrow().clone()
    }

    /// Exclusive access to the state truth. Callers must `publish()` before
    /// releasing the guard (the cache is only refreshed at mutation points).
    pub async fn lock_state(&self) -> tokio::sync::MutexGuard<'_, StateFile> {
        self.state.lock().await
    }

    /// Persist the truth to disk and refresh the read cache. Call while
    /// holding the state lock.
    pub(crate) fn publish(&self, state: &StateFile) {
        if let Err(e) = self.deps.store.save(state) {
            tracing::warn!("failed to save PR state: {e}");
        }
        // send_replace (not send): the cache has no receivers to wake, and
        // send would refuse to update a receiver-less channel.
        self.state_cache.send_replace(state.clone());
    }

    /// Insert jobs into the queue (D6), deduplicated by PR key: an
    /// already-queued key keeps its older due time unless the new job is
    /// forced; in-flight keys are never re-queued. Jobs for repos whose
    /// effective review mode is `off` are dropped, forced or not (D3).
    /// Returns the enqueued keys.
    pub async fn enqueue(&self, jobs: Vec<Job>) -> Vec<String> {
        let mut rt = self.runtime.lock().await;
        // Checked under the runtime lock: a job racing a reload that removed
        // its repo is dropped here instead of slipping into the queue.
        let live = self.live();
        let mut enqueued = Vec::new();
        for job in jobs {
            let reviewing = live
                .repo(&job.repo)
                .is_some_and(|repo| repo.review_mode != ReviewMode::Off);
            if rt.in_flight.contains(&job.key) || !reviewing {
                continue;
            }
            if let Some(existing) = rt.queued.iter_mut().find(|j| j.key == job.key) {
                let mut upgraded = false;
                if job.force && !existing.force {
                    existing.due = job.due;
                    existing.force = true;
                    upgraded = true;
                }
                // D1: a request carrying options replaces the queued run's
                // options; a plain request leaves them intact.
                if !job.overrides.is_empty() && existing.overrides != job.overrides {
                    existing.overrides = job.overrides;
                    upgraded = true;
                }
                // A confirmation upgrades a queued unconfirmed run of the
                // same PR.
                if job.confirmed && !existing.confirmed {
                    existing.confirmed = true;
                    upgraded = true;
                }
                if upgraded {
                    enqueued.push(job.key);
                }
                continue;
            }
            enqueued.push(job.key.clone());
            rt.queued.push(job);
        }
        if !enqueued.is_empty() {
            self.work_available.notify_one();
        }
        enqueued
    }

    /// D5: set the daemon-wide pause end (persisted in the state file, so
    /// it survives restarts). Returns whether the stored value changed.
    pub async fn pause_until(&self, until: DateTime<Utc>) -> bool {
        let mut state = self.lock_state().await;
        let changed = state.paused_until != Some(until);
        if changed {
            state.paused_until = Some(until);
            self.publish(&state);
        }
        changed
    }

    /// D5: lift the pause. Returns whether a pause was in effect at `now`
    /// (an expired leftover is cleared silently).
    pub async fn resume(&self, now: DateTime<Utc>) -> bool {
        let mut state = self.lock_state().await;
        let was_paused = state.is_paused(now);
        if state.paused_until.take().is_some() {
            self.publish(&state);
        }
        was_paused
    }

    /// Queue depth + in-flight count for `GET /status`.
    /// Whether a review of `key` is running right now.
    pub async fn is_in_flight(&self, key: &str) -> bool {
        self.runtime.lock().await.in_flight.contains(key)
    }

    pub async fn queue_stats(&self) -> (usize, usize) {
        let rt = self.runtime.lock().await;
        (rt.queued.len(), rt.in_flight.len())
    }

    /// Keys of queued (not yet running) reviews, oldest-due first.
    pub async fn queued_keys(&self) -> Vec<String> {
        let rt = self.runtime.lock().await;
        let mut queued: Vec<&Job> = rt.queued.iter().collect();
        queued.sort_by_key(|job| job.due);
        queued.iter().map(|job| job.key.clone()).collect()
    }

    pub async fn last_poll_map(&self) -> BTreeMap<String, DateTime<Utc>> {
        self.runtime.lock().await.last_poll.clone()
    }

    /// Poll health per repo (`/status` `poll_health`), limited to the repos
    /// the running config polls: a removed repo or one in mode `off` keeps
    /// no warning alive.
    pub async fn poll_health(&self) -> BTreeMap<String, RepoPollHealth> {
        let live = self.live();
        let rt = self.runtime.lock().await;
        rt.poll_health
            .iter()
            .filter(|(name, _)| {
                live.repo(name)
                    .is_some_and(|repo| repo.review_mode != ReviewMode::Off)
            })
            .map(|(name, h)| (name.clone(), h.clone()))
            .collect()
    }

    /// Whether a fresh daemon process is likely to fix the failing polls
    /// (`/status` `restart_recommended`; see [`health::restart_recommended`]).
    pub async fn restart_recommended(&self) -> bool {
        health::restart_recommended(
            &self.poll_health().await,
            self.started_at.elapsed(),
            (self.options.clock)(),
            &self.options.health,
        )
    }

    /// Resolves once poll health has recommended a restart (immediately if
    /// it already has).
    pub async fn restart_requested(&self) {
        use std::sync::atomic::Ordering;
        loop {
            let notified = self.restart_requested.notified();
            if self.restart_flag.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    /// After a poll pass: raise the restart request once it is recommended.
    async fn check_restart(&self) {
        use std::sync::atomic::Ordering;
        if self.restart_flag.load(Ordering::SeqCst) || !self.restart_recommended().await {
            return;
        }
        let health = self.poll_health().await;
        if let Some(warning) = health::sync_warning(&health, &self.options.health) {
            tracing::warn!(
                "every poll has failed for {} ({} in a row, environment errors): {}; \
                 a fresh daemon process is recommended",
                warning.repos_label(),
                warning.failures,
                warning.error
            );
        }
        self.restart_flag.store(true, Ordering::SeqCst);
        self.restart_requested.notify_waiters();
    }

    /// The soonest scheduled repo poll (`/status` `next_poll`, the menu's
    /// "next check"); `None` before any poll is planned.
    pub async fn next_poll_at(&self) -> Option<DateTime<Utc>> {
        self.runtime.lock().await.next_poll.values().min().copied()
    }

    /// Record a menubar sighting: the IPC auth middleware calls this when
    /// an authenticated request carries `X-Prx-Client: menubar/…` (D3).
    pub fn note_menubar_seen(&self) {
        self.menubar_liveness.note_seen();
    }

    /// True when a client announced itself within `window` (D3: the menubar
    /// polls every 10 s, so the daemon uses 90 s ≈ 9 missed polls).
    pub fn menubar_recently_seen(&self, window: Duration) -> bool {
        self.menubar_liveness.recently_seen(window)
    }
}

// ------------------------------------------------------------- pid guard

#[derive(Debug, Error)]
pub enum PidError {
    #[error("daemon already running (pid {0})")]
    AlreadyRunning(u32),
    #[error("failed to write pid file {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Single-instance guard (A16): `daemon.pid` is created exclusively; a
/// stale file (owning process gone) is reclaimed. On drop the file is
/// removed only if it still names this process, so a successor's file is
/// never deleted.
#[derive(Debug)]
pub struct PidGuard {
    path: PathBuf,
    pid: u32,
}

impl PidGuard {
    pub fn acquire(data_dir: &Path) -> Result<PidGuard, PidError> {
        let path = data_dir.join("daemon.pid");
        std::fs::create_dir_all(data_dir).map_err(|source| PidError::Write {
            path: path.clone(),
            source,
        })?;
        for _ in 0..3 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    use std::io::Write;
                    let pid = std::process::id();
                    writeln!(file, "{pid}").map_err(|source| PidError::Write {
                        path: path.clone(),
                        source,
                    })?;
                    return Ok(PidGuard { path, pid });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    match pid_file_owner(&path) {
                        // Another live process owns it: single instance (A16).
                        Some(pid) if pid != std::process::id() => {
                            return Err(PidError::AlreadyRunning(pid));
                        }
                        // Our own leftover file (crash without drop), or a
                        // stale, reused, or unreadable one: reclaim.
                        _ => {}
                    }
                    let _ = std::fs::remove_file(&path);
                }
                Err(source) => return Err(PidError::Write { path, source }),
            }
        }
        Err(PidError::Write {
            path,
            source: std::io::Error::other("pid file could not be created after reclaiming"),
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        if read_pid(&self.path) == Some(self.pid) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Read the pid recorded in a pid file, if it parses and can name one
/// process (see [`signalable_pid`]); anything else reads as no pid at all,
/// so a damaged file is reclaimed like any other stale one.
pub fn read_pid(path: &Path) -> Option<u32> {
    let pid = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    signalable_pid(pid).map(|_| pid)
}

/// How much later than its pid file a process may appear to have started
/// and still count as the file's writer: process start times and file
/// mtimes come from different clocks and granularities (whole-second boot
/// time on Linux).
const PID_FILE_START_SLACK: Duration = Duration::from_secs(2);

/// The pid a pid file names, while that process is still the one that
/// wrote it: alive, and started no later than the file was written. After
/// a reboot or a crash the recorded pid can be handed to an unrelated
/// process; that one started after the file, so the file reads as stale
/// instead of as a running daemon that nothing can start over or that
/// `prx daemon stop` would signal. When the start time cannot be read the
/// live process is trusted, as before.
pub fn pid_file_owner(path: &Path) -> Option<u32> {
    let pid = read_pid(path)?;
    if !process_alive(pid) {
        return None;
    }
    let written = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    match (written, process_start_time(pid)) {
        (Some(written), Some(started)) if started > written + PID_FILE_START_SLACK => None,
        _ => Some(pid),
    }
}

/// When the process `pid` started, from `sysctl(KERN_PROC_PID)`, which
/// (unlike `proc_pidinfo`) also answers for other users' processes.
#[cfg(target_os = "macos")]
fn process_start_time(pid: u32) -> Option<std::time::SystemTime> {
    let pid = signalable_pid(pid)?;
    // libc has no `kinfo_proc` for Apple targets. The struct is 648 bytes,
    // and its first field, `kp_proc.p_starttime`, is a `struct timeval`
    // (i64 seconds, then i32 microseconds) on both arm64 and x86_64.
    let mut info = [0u8; 648];
    let mut len = info.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    // SAFETY: `mib` names a 4-level sysctl and `info`/`len` describe a
    // writable buffer of `len` bytes; nothing is written (`newp` is null).
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            info.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // No such process answers rc 0 with nothing written.
    if rc != 0 || len < 12 {
        return None;
    }
    let secs = i64::from_ne_bytes(info[0..8].try_into().ok()?);
    let micros = i32::from_ne_bytes(info[8..12].try_into().ok()?);
    let since_epoch = Duration::from_secs(u64::try_from(secs).ok()?)
        + Duration::from_micros(u64::try_from(micros).ok()?);
    std::time::UNIX_EPOCH.checked_add(since_epoch)
}

/// When the process `pid` started: `/proc/<pid>/stat` field 22 (clock ticks
/// since boot) plus the boot time from `/proc/stat`.
#[cfg(target_os = "linux")]
fn process_start_time(pid: u32) -> Option<std::time::SystemTime> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields are counted after the parenthesised command name, which may
    // itself hold spaces or parentheses; field 3 is the first one after it.
    let ticks: u64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    let boot: u64 = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // SAFETY: sysconf only reads a configuration value.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let hz = u64::try_from(hz).ok().filter(|hz| *hz > 0)?;
    let since_boot = Duration::from_millis(ticks.checked_mul(1000)? / hz);
    std::time::UNIX_EPOCH.checked_add(Duration::from_secs(boot) + since_boot)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_start_time(_pid: u32) -> Option<std::time::SystemTime> {
    None
}

/// `pid` as kill(2) takes it, when it names exactly one process. Zero and
/// values past `i32::MAX` (negative once cast) address the caller's process
/// group or every process the user owns instead, so they must never reach
/// kill(2): a pid file holding one would otherwise read as a running daemon,
/// and `prx daemon stop` would signal far more than a daemon.
#[cfg(unix)]
fn signalable_pid(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0)
}

#[cfg(not(unix))]
fn signalable_pid(pid: u32) -> Option<u32> {
    (pid > 0).then_some(pid)
}

/// True when a process with this pid exists. `kill(pid, 0)` sends no signal;
/// EPERM means the process is alive but owned by another user.
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Some(pid) = signalable_pid(pid) else {
        return false;
    };
    // SAFETY: kill(2) with signal 0 performs only the permission check.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}

// ------------------------------------------------------------- lifecycle

/// Foreground daemon entry: `prx daemon start --foreground` (user-facing and
/// the detached child's re-exec target). Logging is initialized by `main`.
pub async fn run_foreground() -> Result<()> {
    let config_path = paths::config_path();
    let config = Config::load(&config_path).context("cannot start the daemon")?;
    config.validate().context("configuration is invalid")?;
    let deps = Deps::production(config_path, paths::data_dir());

    let pid_guard = PidGuard::acquire(&deps.data_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    // A daemon runs again: the last `prx daemon stop` no longer applies.
    let _ = std::fs::remove_file(paths::daemon_stop_marker());
    let handle = spawn_core(deps, config, SchedulerOptions::default(), Some(pid_guard)).await?;
    let supervised = supervised_for_restart();
    tracing::info!(
        "prx daemon started (pid {}): watching {} repo(s), IPC on 127.0.0.1:{}{}",
        handle.shared.pid,
        handle.shared.live().repos.len(),
        handle.port,
        if supervised { ", supervised" } else { "" }
    );

    // A supervised daemon whose polls keep failing in a way a fresh process
    // can fix (see `health::restart_recommended`) exits for a restart; an
    // unsupervised one keeps running and reports the failures in `/status`.
    let restart = async {
        if supervised {
            handle.shared.restart_requested().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    let restarting = tokio::select! {
        _ = wait_for_shutdown_signal() => false,
        _ = restart => true,
    };
    if restarting {
        tracing::warn!(
            "exiting with code {RESTART_EXIT_CODE} so the supervisor starts a fresh daemon"
        );
        handle.shutdown().await;
        return Err(anyhow::Error::new(RestartRequested));
    }
    // Graceful shutdown choice (documented): stop scheduling, let the current
    // tick finish, persist state, and exit. In-flight reviews are abandoned —
    // the pipeline persists state only at completion, so state.json stays
    // consistent, and the agent child is killed via kill_on_drop. Queued but
    // unstarted jobs are discarded; the next start re-discovers everything
    // by polling (A8: creation-time cooldowns make that safe).
    tracing::info!("shutdown signal received; finishing up");
    handle.shutdown().await;
    Ok(())
}

/// Exit code of a daemon that stopped so its supervisor starts a fresh one
/// (`EX_TEMPFAIL`). launchd's `KeepAlive { SuccessfulExit = false }`,
/// systemd's `Restart=on-failure`, and PRX.app all restart a non-zero exit.
pub const RESTART_EXIT_CODE: i32 = 75;

/// The error `run_foreground` returns when it stopped for a restart; `main`
/// turns it into [`RESTART_EXIT_CODE`].
#[derive(Debug, Error)]
#[error("the daemon stopped so its supervisor starts a fresh one")]
pub struct RestartRequested;

/// Whether something will start this daemon again if it exits non-zero:
/// launchd running it as the `prx daemon install` job, or a supervisor that
/// set `PRX_SUPERVISED` (PRX.app, the systemd unit) and is still its parent.
/// A daemon orphaned by an app that has exited (reparented to pid 1) is not
/// supervised: it keeps running, and the next PRX.app replaces it.
pub fn supervised_for_restart() -> bool {
    let launchd =
        std::env::var("XPC_SERVICE_NAME").is_ok_and(|name| name == crate::autostart::LAUNCHD_LABEL);
    let flagged = std::env::var_os(SUPERVISED_ENV).is_some_and(|v| !v.is_empty());
    launchd || (flagged && parent_alive())
}

/// Set by a supervisor that restarts the daemon when it exits non-zero.
pub const SUPERVISED_ENV: &str = "PRX_SUPERVISED";

#[cfg(unix)]
fn parent_alive() -> bool {
    // SAFETY: getppid(2) cannot fail.
    let parent = unsafe { libc::getppid() };
    parent != 1
}

#[cfg(not(unix))]
fn parent_alive() -> bool {
    false
}

/// Resolve the shutdown future: SIGTERM and SIGINT (unix).
async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("cannot install SIGTERM handler");
        let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .expect("cannot install SIGINT handler");
        tokio::select! {
            _ = term.recv() => {},
            _ = int.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// A running daemon instance (production foreground run or in-process test).
pub struct DaemonHandle {
    pub port: u16,
    pub token: String,
    pub shared: Arc<Shared>,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _pid_guard: Option<PidGuard>,
}

impl DaemonHandle {
    /// Stop the daemon: signal shutdown, join the core tasks, and wait
    /// (bounded) for in-flight jobs to wind down.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let (_, in_flight) = self.shared.queue_stats().await;
            if in_flight == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        drop(self._pid_guard.take());
    }
}

/// Spawn the IPC server + scheduler + drainer + config-reload watcher as
/// tokio tasks, running on `config` (validated here). Shared by
/// `run_foreground` and the in-process test harness.
pub async fn spawn_core(
    deps: Deps,
    config: Config,
    options: SchedulerOptions,
    pid_guard: Option<PidGuard>,
) -> Result<DaemonHandle> {
    // A17: compact history older than the retention window on daemon start.
    if let Err(e) = history::compact(&deps.history_path, HISTORY_RETENTION_DAYS) {
        tracing::warn!("history compaction failed: {e}");
    }

    let token = crate::ipc::generate_token();
    let shared = Arc::new(Shared::new(deps, config, token, options)?);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let (listener, port) = crate::ipc::bind(&shared).await?;
    let server = tokio::spawn(crate::ipc::serve(
        listener,
        shared.clone(),
        shutdown_rx.clone(),
    ));
    let scheduler = tokio::spawn(scheduler_loop(shared.clone(), shutdown_rx.clone()));
    let drainer = tokio::spawn(drain_loop(shared.clone(), shutdown_rx.clone()));
    let reloader = tokio::spawn(config_reload_loop(shared.clone(), shutdown_rx.clone()));

    Ok(DaemonHandle {
        port,
        token: shared.token.clone(),
        shared,
        shutdown_tx,
        tasks: vec![server, scheduler, drainer, reloader],
        _pid_guard: pid_guard,
    })
}

/// `prx daemon start` (detached): re-exec this binary in the background.
/// The child survives the parent via `process_group(0)` and nulled stdio.
pub fn start_detached() -> Result<()> {
    if let Some(pid) = pid_file_owner(&paths::daemon_pid_file()) {
        // A16: starting twice is idempotent.
        println!("daemon already running (pid {pid})");
        return Ok(());
    }
    // A token file still here was left by a daemon that was killed. The new
    // daemon writes a fresh token last, once its IPC API is bound, so a
    // token that differs from this one is the readiness signal below.
    let stale_token = std::fs::read(paths::daemon_token_file()).ok();

    // The child's stderr goes to the file PRX.app uses for the daemons it
    // spawns, so an error that ends the start (bad config, corrupt state) is
    // kept and can be reported here rather than lost with a nulled stderr.
    let stderr_log = paths::logs_dir().join("daemon-stderr.log");
    let _ = std::fs::create_dir_all(paths::logs_dir());
    let stderr_start = std::fs::metadata(&stderr_log).map_or(0, |m| m.len());
    let stderr = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&stderr_log)
        .map(std::process::Stdio::from)
        .unwrap_or_else(|_| std::process::Stdio::null());

    let exe = std::env::current_exe().context("cannot locate the prx binary")?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["daemon", "start", "--foreground"])
        .env("PRX_DAEMON_CHILD", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().context("failed to spawn the daemon process")?;
    let pid = child.id();
    // Started means ready: the pid file is claimed and the IPC API is
    // published, so a command run right after this one reaches the daemon
    // instead of falling back to in-process execution beside it (A4).
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        let published = std::fs::read(paths::daemon_token_file())
            .ok()
            .filter(|token| !token.is_empty() && Some(token) != stale_token.as_ref());
        if read_pid(&paths::daemon_pid_file()) == Some(pid) && published.is_some() {
            println!("daemon started (pid {pid})");
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            match startup_error(&stderr_log, stderr_start) {
                Some(reason) => bail!("daemon did not start: {reason}"),
                None => bail!(
                    "daemon (pid {pid}) exited during startup ({status}) — \
                     check `prx daemon logs`"
                ),
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!(
        "daemon (pid {pid}) did not become ready within {}s — \
         check `prx daemon logs`",
        STARTUP_TIMEOUT.as_secs()
    );
}

/// How long `prx daemon start` waits for the detached daemon to be ready.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The error a daemon child printed before it exited: the last non-empty
/// line it added to `stderr_log` past byte `from`, without the CLI's
/// `error: ` prefix.
fn startup_error(stderr_log: &Path, from: u64) -> Option<String> {
    let bytes = std::fs::read(stderr_log).ok()?;
    let added = bytes.get(usize::try_from(from).ok()?..)?;
    String::from_utf8_lossy(added)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(|line| line.strip_prefix("error: ").unwrap_or(line).to_string())
}

/// `prx daemon stop`: SIGTERM, wait for exit, SIGKILL only as last resort.
pub async fn run_stop() -> Result<()> {
    let pid_path = paths::daemon_pid_file();
    let Some(pid) = read_pid(&pid_path) else {
        println!("daemon not running");
        return Ok(());
    };
    if !process_alive(pid) {
        println!("stale pid file (pid {pid} is gone); removed");
        let _ = std::fs::remove_file(&pid_path);
        return Ok(());
    }
    if pid_file_owner(&pid_path) != Some(pid) {
        // The pid was reused (after a reboot, say): never signal that process.
        println!("stale pid file (pid {pid} now belongs to another process); removed");
        let _ = std::fs::remove_file(&pid_path);
        return Ok(());
    }
    // Tell PRX.app this stop is deliberate, so it does not start a new
    // daemon on its own; the next daemon start removes the marker.
    let _ = std::fs::write(paths::daemon_stop_marker(), format!("{pid}\n"));
    send_signal(pid, libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !process_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if process_alive(pid) {
        tracing::warn!("daemon pid {pid} ignored SIGTERM; sending SIGKILL");
        send_signal(pid, libc::SIGKILL);
        tokio::time::sleep(Duration::from_secs(2)).await;
        if process_alive(pid) {
            bail!("daemon (pid {pid}) did not exit");
        }
    }
    if read_pid(&pid_path) == Some(pid) {
        let _ = std::fs::remove_file(&pid_path);
    }
    println!("daemon stopped");
    Ok(())
}

#[cfg(unix)]
fn send_signal(pid: u32, signal: i32) {
    let Some(pid) = signalable_pid(pid) else {
        return;
    };
    // SAFETY: plain kill(2) with a constant signal number.
    let _ = unsafe { libc::kill(pid, signal) };
}

#[cfg(not(unix))]
fn send_signal(_pid: u32, _signal: i32) {}

/// `prx daemon status`: pid file + process liveness (A16).
pub fn run_status_cmd() {
    let pid_path = paths::daemon_pid_file();
    let Some(pid) = read_pid(&pid_path) else {
        println!("daemon not running");
        return;
    };
    if pid_file_owner(&pid_path) != Some(pid) {
        println!("daemon not running (stale pid file: pid {pid})");
        return;
    }
    match std::fs::read_to_string(paths::daemon_port_file()) {
        Ok(port) => println!(
            "daemon running (pid {pid}, IPC on 127.0.0.1:{})",
            port.trim()
        ),
        Err(_) => println!("daemon running (pid {pid})"),
    }
}

/// `prx daemon logs`: tail the last 100 lines of the newest log file (A15).
pub fn run_logs_cmd() -> Result<()> {
    let logs_dir = paths::logs_dir();
    let newest = newest_log_file(&logs_dir)
        .ok_or_else(|| anyhow::anyhow!("no daemon logs yet under {}", logs_dir.display()))?;
    let raw = std::fs::read_to_string(&newest).unwrap_or_default();
    let lines: Vec<&str> = raw.lines().collect();
    let skip = lines.len().saturating_sub(100);
    for line in &lines[skip..] {
        println!("{line}");
    }
    Ok(())
}

/// Newest `prx.log.YYYY-MM-DD` in `dir` (by parsed date; unparseable names
/// like editor temp files are ignored).
pub fn newest_log_file(dir: &Path) -> Option<PathBuf> {
    let mut files: Vec<(chrono::NaiveDate, PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter_map(|p| {
            let date = p
                .file_name()?
                .to_string_lossy()
                .strip_prefix("prx.log.")?
                .parse::<chrono::NaiveDate>()
                .ok()?;
            Some((date, p))
        })
        .collect();
    files.sort_by_key(|(date, _)| *date);
    files.pop().map(|(_, path)| path)
}

// ------------------------------------------------------------- scheduler

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollMode {
    /// Poll every repo (startup, /review-now).
    All,
    /// Poll only repos whose (jittered) interval has elapsed.
    Due,
}

async fn scheduler_loop(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(shared.options.tick);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The poll passes watch shutdown through their own receiver: one that
    // gives up waiting for the state lock leaves the notification unseen on
    // `shutdown`, so the loop below still breaks on it.
    let mut poll_shutdown = shutdown.clone();
    if shared.options.startup_poll {
        poll_repos(&shared, PollMode::All, &mut poll_shutdown).await;
    }
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = ticker.tick() => poll_repos(&shared, PollMode::Due, &mut poll_shutdown).await,
            _ = shared.poll_requested.notified() => {
                // D1: review-now (menu "Refresh now") implies a reload check,
                // run first so the poll already covers newly added repos.
                let _ = shared.check_config_file().await;
                poll_repos(&shared, PollMode::All, &mut poll_shutdown).await;
            }
            // Added repos have no next_poll yet, so a Due pass polls them.
            _ = shared.config_applied.notified() => {
                poll_repos(&shared, PollMode::Due, &mut poll_shutdown).await
            }
        }
    }
}

/// D1: hash-poll the config file every `options.config_check` and apply
/// changes (no-op when the daemon has no config path to watch).
async fn config_reload_loop(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    if shared.deps.config_path.is_none() {
        return;
    }
    let mut ticker = tokio::time::interval(shared.options.config_check);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = ticker.tick() => {
                let _ = shared.check_config_file().await;
            }
        }
    }
}

/// Poll repos per `mode`, sync state through the machine, and enqueue every
/// due PR. One failed poll is logged and retried after the normal interval —
/// it must never stall the other repos or the queue.
///
/// Review-mode and schedule gates (D3/D11): a repo in mode `off` is not
/// polled at all (no GitHub calls, nothing enqueued, so no poll-driven
/// notifications; its last-known state keeps serving). A repo with an
/// effective `schedule` keeps polling on `poll_interval`, but its due-scan
/// only runs at schedule ticks — the tick also forces a fresh poll so the
/// scan sees current state; cooldowns and skip rules still decide which PRs
/// are due there.
///
/// A running review holds the state lock until it ends, so the pass also
/// watches `shutdown` while it waits for the lock and returns at once when
/// the daemon is stopping: a graceful stop must not wait out an agent run.
/// Only the wait is abandoned; a sync that has the lock always runs to its
/// save.
async fn poll_repos(shared: &Arc<Shared>, mode: PollMode, shutdown: &mut watch::Receiver<bool>) {
    let now = (shared.options.clock)();
    let mut due_jobs = Vec::new();
    // One config snapshot per pass; a reload mid-pass applies from the next.
    let live = shared.live();
    for repo in &live.repos {
        if repo.review_mode == ReviewMode::Off {
            continue;
        }
        let (cadence, next_poll) = {
            let mut rt = shared.runtime.lock().await;
            let cadence = review_cadence(&mut rt.next_review_tick, repo, now);
            (cadence, rt.next_poll.get(&repo.name).copied())
        };
        if mode == PollMode::Due && cadence != ReviewCadence::Tick && now < next_poll.unwrap_or(now)
        {
            continue;
        }
        let deps = EffectsDeps::for_repo(&shared.deps.notifier, &live.tiers, repo);
        // Stopping (the flag stays set once a pass has seen the change).
        if *shutdown.borrow() {
            return;
        }
        let outcome = {
            let mut state = tokio::select! {
                biased;
                state = shared.lock_state() => state,
                _ = shutdown.changed() => return,
            };
            match status::sync_repo(&shared.deps.gh, repo, &mut state, now, &deps).await {
                Ok(()) => {
                    state.last_poll = Some(now);
                    // D5: a pause stops the due-scan but not the poll; a
                    // tick that arrives while paused is still consumed below.
                    let origin = match cadence {
                        ReviewCadence::Tick => EnqueueOrigin::ScheduledTick,
                        _ => EnqueueOrigin::DueScan,
                    };
                    if cadence != ReviewCadence::Waiting
                        && pause::enqueue_allowed(&state, repo.review_mode, origin, now)
                    {
                        for (key, rec) in state.prs.iter() {
                            if rec.repo == repo.name
                                && machine::is_review_due(rec, &repo.cooldown, now)
                            {
                                due_jobs.push(Job {
                                    key: key.clone(),
                                    repo: repo.name.clone(),
                                    due: now,
                                    force: false,
                                    overrides: ReviewOverrides::default(),
                                    confirmed: false,
                                });
                            }
                        }
                    }
                    shared.publish(&state);
                    Ok(())
                }
                Err(e) => {
                    tracing::warn!("poll of {} failed: {e}", repo.name);
                    Err(e.to_string())
                }
            }
        };
        let synced = outcome.is_ok();
        let mut rt = shared.runtime.lock().await;
        if shared.live().repo(&repo.name).is_none() {
            // Removed by a reload while this pass ran: leave it unscheduled.
            continue;
        }
        if synced {
            rt.last_poll.insert(repo.name.clone(), now);
        }
        let record = rt.poll_health.entry(repo.name.clone()).or_default();
        record.poll_interval_minutes = repo.poll_interval_minutes;
        match &outcome {
            Ok(()) => record.record_success(now),
            Err(error) => record.record_failure(now, error),
        }
        // Failed polls retry after the plain interval (no jitter) rather than
        // hammering gh every tick.
        rt.next_poll.insert(
            repo.name.clone(),
            next_poll_after(repo, now, shared.options, synced),
        );
        if cadence == ReviewCadence::Tick {
            // The tick is consumed even when its poll failed (like a cron
            // job that errored): the next attempt is the next tick, not a
            // retry storm against a failing gh.
            match repo
                .schedule
                .as_deref()
                .and_then(|e| next_schedule_tick(e, now))
            {
                Some(tick) => rt.next_review_tick.insert(repo.name.clone(), tick),
                None => rt.next_review_tick.remove(&repo.name),
            };
        }
    }
    if !due_jobs.is_empty() {
        shared.enqueue(due_jobs).await;
    }
    shared.check_restart().await;
}

/// Whether a reload that turns `old` into `new` (same repo) should poll the
/// repo now instead of keeping its planned `next_poll`: its interval
/// changed, or it was switched from `off` (not polled, so its plan is
/// stale) to an active mode.
fn reschedules_now(old: &EffectiveRepo, new: &EffectiveRepo) -> bool {
    old.poll_interval_minutes != new.poll_interval_minutes
        || (old.review_mode == ReviewMode::Off && new.review_mode != ReviewMode::Off)
}

/// When a repo's due-scan may enqueue reviews (D11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewCadence {
    /// No schedule: every successful poll runs the due-scan (pre-D11).
    Interval,
    /// Scheduled, between ticks: poll for freshness, enqueue nothing.
    Waiting,
    /// Scheduled and a tick has arrived: poll now and run the due-scan.
    Tick,
}

/// Classify `repo` against its schedule tick at `now`. A repo first seen
/// with a schedule (startup, reload, changed expression) gets its next
/// upcoming tick and waits for it — it never enqueues on sight.
fn review_cadence(
    ticks: &mut BTreeMap<String, DateTime<Utc>>,
    repo: &EffectiveRepo,
    now: DateTime<Utc>,
) -> ReviewCadence {
    let Some(expr) = repo.schedule.as_deref() else {
        ticks.remove(&repo.name);
        return ReviewCadence::Interval;
    };
    match ticks.get(&repo.name) {
        Some(tick) if now >= *tick => ReviewCadence::Tick,
        Some(_) => ReviewCadence::Waiting,
        None => {
            if let Some(tick) = next_schedule_tick(expr, now) {
                ticks.insert(repo.name.clone(), tick);
            }
            ReviewCadence::Waiting
        }
    }
}

/// The first tick of cron `expr` strictly after `now`, evaluated in local
/// time (D11). `None` for an expression with no future fire (or one that
/// fails to parse — validation rejects those before they get here).
pub fn next_schedule_tick(expr: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    next_schedule_tick_in(expr, now, &chrono::Local)
}

/// [`next_schedule_tick`] evaluated in time zone `tz`.
///
/// The cron expression is walked over naive wall-clock times (as if UTC, so
/// the `cron` crate never meets a DST transition: in `tz` directly it skips
/// fires in a repeated or skipped hour, and panics in zones whose local
/// midnight does not exist). Each wall-clock candidate is then resolved
/// with [`resolve_wall_clock`], and the first instant strictly after `now`
/// wins — so a wall-clock time that repeats fires once and no instant fires
/// twice.
fn next_schedule_tick_in<Tz: chrono::TimeZone>(
    expr: &str,
    now: DateTime<Utc>,
    tz: &Tz,
) -> Option<DateTime<Utc>> {
    let schedule = config::parse_schedule(expr).ok()?;
    let wall_now = now.with_timezone(tz).naive_local().and_utc();
    // Candidates resolving to <= now only occur inside a repeated hour, so
    // the bound is a hang guard, never reached in practice.
    schedule
        .after(&wall_now)
        .take(10_000)
        .find_map(|wall| resolve_wall_clock(tz, &wall.naive_utc()).filter(|tick| *tick > now))
}

/// The instant a cron wall-clock time `wall` denotes in `tz`: the instant
/// itself; the *first* occurrence of a repeated (fall-back) time; and for a
/// skipped (spring-forward) time, the same wall-clock distance past the
/// gap's start (e.g. 02:30 in a 02:00→03:00 gap fires at 03:30).
fn resolve_wall_clock<Tz: chrono::TimeZone>(
    tz: &Tz,
    wall: &chrono::NaiveDateTime,
) -> Option<DateTime<Utc>> {
    if let Some(tick) = tz.from_local_datetime(wall).earliest() {
        return Some(tick.with_timezone(&Utc));
    }
    // In a gap: step back to the last valid wall-clock time before it and
    // carry the offset in effect there forward (gaps are at most hours).
    (1..=4 * 24).find_map(|quarters| {
        let back = chrono::Duration::minutes(15 * quarters);
        tz.from_local_datetime(&(*wall - back))
            .earliest()
            .map(|before| (before + back).with_timezone(&Utc))
    })
}

/// The next poll time for a repo: configured interval × test scale, ±10%
/// jitter when enabled (A7). `jitter_on=false` also skips jitter (failed
/// polls and tests that need determinism).
fn next_poll_after(
    repo: &EffectiveRepo,
    now: DateTime<Utc>,
    options: SchedulerOptions,
    jitter_on: bool,
) -> DateTime<Utc> {
    let mut secs = repo.poll_interval_minutes as f64 * 60.0 * options.interval_scale;
    if options.jitter && jitter_on {
        secs *= rand::rng().random_range(0.9f64..1.1);
    }
    let millis = (secs * 1000.0).max(1000.0) as i64;
    now + chrono::Duration::milliseconds(millis)
}

/// Drainer: pop the oldest-due queued job while the D6 concurrency cap has a
/// free slot, and run it. Sleeps on `work_available` when there is nothing
/// runnable (empty queue or cap reached — job completion wakes it).
async fn drain_loop(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    loop {
        let job = {
            let mut rt = shared.runtime.lock().await;
            let next = rt
                .queued
                .iter()
                .enumerate()
                .min_by_key(|(_, job)| job.due)
                .map(|(i, _)| i);
            match next {
                Some(i) if shared.semaphore.available_permits() > 0 => {
                    let job = rt.queued.remove(i);
                    rt.in_flight.insert(job.key.clone());
                    Some(job)
                }
                _ => None,
            }
        };
        if let Some(job) = job {
            match shared.semaphore.clone().acquire_owned().await {
                Ok(permit) => {
                    let key = job.key.clone();
                    let run = execute_job(shared.clone(), job, permit);
                    tokio::spawn(supervise_job(shared.clone(), key, run));
                }
                Err(_) => break, // semaphore closed: shutting down
            }
        } else {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = shared.work_available.notified() => {}
            }
        }
    }
}

/// Run a job as its own task and clean up if it does not reach
/// [`finish_job`]. A panic inside the job unwinds only that task: the
/// concurrency slot comes back with the dropped permit, but the key would
/// stay in the in-flight set until restart, so the PR could never be queued
/// again and a graceful stop would wait for it.
async fn supervise_job<F>(shared: Arc<Shared>, key: String, run: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if let Err(e) = tokio::spawn(run).await {
        tracing::error!("{key}: review job ended abnormally: {e}");
        shared.runtime.lock().await.in_flight.remove(&key);
        shared.work_available.notify_one();
    }
}

/// Run one queued review. The state lock is held for the whole pipeline run:
/// all state writes flow through this single owner (A4), which is what makes
/// a restart unable to duplicate a review. A failed review never stops the
/// queue — the pipeline already ran the on_failure effects; we log and move
/// on (DEV-PLAN §9).
async fn execute_job(shared: Arc<Shared>, job: Job, permit: tokio::sync::OwnedSemaphorePermit) {
    // The config in force when the job starts governs the whole run.
    let live = shared.live();
    let Some(repo) = live.repo(&job.repo).cloned() else {
        tracing::warn!(
            "{}: repo no longer configured; dropping queued review",
            job.key
        );
        finish_job(&shared, &job, permit).await;
        return;
    };
    // D3: the mode may have turned `off` between dequeue and here.
    if repo.review_mode == ReviewMode::Off {
        tracing::info!("{}: review mode is off; dropping queued review", job.key);
        finish_job(&shared, &job, permit).await;
        return;
    }

    // Non-force jobs re-check due-ness against fresh state: a snooze or
    // ignore may have landed between enqueue and execution (A22: forced
    // jobs bypass this check).
    if !job.force {
        let now = (shared.options.clock)();
        let due = {
            let state = shared.lock_state().await;
            state
                .prs
                .get(&job.key)
                .is_some_and(|rec| machine::is_review_due(rec, &repo.cooldown, now))
        };
        if !due {
            tracing::debug!("{}: no longer due; dropping queued review", job.key);
            finish_job(&shared, &job, permit).await;
            return;
        }
    }

    // D2: per-run options apply to a clone of the live repo settings. The
    // engine is re-validated here: the config may have reloaded since the
    // enqueue, and a vanished engine fails through the normal failure path.
    let (repo, fresh_session, unusable) =
        match review::apply_overrides(&live.config, &repo, &job.overrides) {
            Ok((run_repo, fresh_session)) => (run_repo, fresh_session, None),
            Err(e) => {
                // Recorded under the requested engine; the retained session
                // is left alone (fresh_session), as for any override run.
                let mut run_repo = repo.clone();
                run_repo.engine = job.overrides.engine.clone().unwrap_or(run_repo.engine);
                (run_repo, true, Some(format!("{e:#}")))
            }
        };

    tracing::info!("reviewing {}", job.key);
    let writer = shared
        .deps
        .gh
        .for_credential(repo.identity.credential.as_deref());
    let pipeline = review::Pipeline {
        gh: &shared.deps.gh,
        writer: &writer,
        adapter: &shared.deps.adapter,
        notifier: &shared.deps.notifier,
        repo: &repo,
        tiers: &live.tiers,
        store: &shared.deps.store,
        dry_run: false,
        fresh_session,
        confirmed: job.confirmed,
    };
    if let Some(reason) = unusable {
        let outcome = {
            let mut state = shared.lock_state().await;
            let result = pipeline
                .fail_before_run(
                    &mut state,
                    &job.key,
                    review::FailureKind::EngineConfig,
                    reason,
                )
                .await;
            shared.publish(&state);
            result
        };
        match outcome {
            Ok(outcome) => tracing::warn!("{}: {:?}", job.key, outcome),
            Err(e) => tracing::warn!("{}: review failed: {e:#}", job.key),
        }
        finish_job(&shared, &job, permit).await;
        return;
    }
    // The review proper — through its state transition, history, and
    // completion notifications — commits under the state lock.
    let outcome = {
        let mut state = shared.lock_state().await;
        let result = pipeline
            .run_with_extra_prompt(&mut state, &job.key, job.overrides.extra_prompt.as_deref())
            .await;
        shared.publish(&state);
        result
    };
    match outcome {
        Ok(review::ReviewOutcome::Completed(c)) => {
            tracing::info!(
                "{}: reviewed ({:?}) — {} blocking, {} nits",
                job.key,
                c.verdict,
                c.blocking_count,
                c.nit_count
            );
            auto_open(&shared, &repo, &job, c.verdict).await;
            // Design B2: without a manifest brief, the on-demand brief comes
            // last, generated with the state lock released (it may take up
            // to its timeout) and stored afterwards under a short re-lock.
            // The job stays in flight until then, so no second review of
            // this PR interleaves. A brief already running for this PR
            // (`POST /brief`) stands in for it.
            if let Some(request) = &c.brief_request {
                if shared.try_begin_brief(&job.key) {
                    let run = pipeline.generate_brief(request).await;
                    let stored = {
                        let mut state = shared.lock_state().await;
                        let stored = review::store_brief(&mut state, request, &run, Utc::now());
                        shared.publish(&state);
                        stored
                    };
                    shared.end_brief(&job.key, run.error.filter(|_| !stored));
                } else {
                    tracing::info!(
                        "{}: a brief is already being written; skipping the post-review brief",
                        job.key
                    );
                }
            }
        }
        Ok(other) => tracing::info!("{}: {:?}", job.key, other),
        // The PR could not be read before the engine ran: without a record
        // of it the PR would read "ready for review" forever with the
        // reason only in the log. Recorded like any failed review (state,
        // history, banner; the cooldown restarts, so no hot loop).
        // Refusals (skipped, already in review, nothing to review) carry no
        // marker and are only logged.
        Err(e) => match e.downcast_ref::<review::PreRunFailure>().copied() {
            Some(pre) => {
                let recorded = {
                    let mut state = shared.lock_state().await;
                    let result = pipeline
                        .fail_before_run(&mut state, &job.key, pre.kind, format!("{e:#}"))
                        .await;
                    shared.publish(&state);
                    result
                };
                if let Err(unrecorded) = recorded {
                    tracing::warn!(
                        "{}: review failed: {}; not recorded: {unrecorded:#}",
                        job.key,
                        review::sanitize_failure(&format!("{e:#}"))
                    );
                }
            }
            None => tracing::warn!(
                "{}: review failed: {}",
                job.key,
                review::sanitize_failure(&format!("{e:#}"))
            ),
        },
    }
    finish_job(&shared, &job, permit).await;
}

/// Verdict-triggered auto-open (design D9; spec prx/browser-open): after a
/// completed review — monitor mode included, never failed/skipped runs —
/// open the PR's `html_url` in the effective browser when `auto_open`
/// matches the verdict. Best-effort: failures are logged. Runs outside the
/// state lock, on the blocking pool (the opener waits for its process).
async fn auto_open(shared: &Arc<Shared>, repo: &EffectiveRepo, job: &Job, verdict: Verdict) {
    if !browser::auto_open_matches(repo.auto_open, verdict) {
        return;
    }
    let Some((repo_name, number)) = job
        .key
        .rsplit_once('#')
        .and_then(|(r, n)| Some((r.to_string(), n.parse::<u64>().ok()?)))
    else {
        return;
    };
    let url = status::pr_html_url(&repo_name, number);
    let opener = shared.deps.opener.clone();
    let browser_cfg = repo.browser.clone();
    let key = job.key.clone();
    tracing::info!("{key}: auto_open {:?}: opening {url}", repo.auto_open);
    let opened =
        tokio::task::spawn_blocking(move || browser::open_url(opener.as_ref(), &browser_cfg, &url))
            .await;
    match opened {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!("{key}: auto-open failed: {e}"),
        Err(e) => tracing::warn!("{key}: auto-open task failed: {e}"),
    }
}

/// One on-demand brief run (design B2): generate outside the state lock,
/// then store under a short lock and publish. Failures are logged and
/// returned; the previous brief stays.
async fn run_brief(
    shared: &Arc<Shared>,
    live: &LiveConfig,
    repo: &EffectiveRepo,
    request: &review::BriefRequest,
) -> Option<String> {
    let writer = shared
        .deps
        .gh
        .for_credential(repo.identity.credential.as_deref());
    let pipeline = review::Pipeline {
        gh: &shared.deps.gh,
        writer: &writer,
        adapter: &shared.deps.adapter,
        notifier: &shared.deps.notifier,
        repo,
        tiers: &live.tiers,
        store: &shared.deps.store,
        dry_run: false,
        fresh_session: true,
        confirmed: false,
    };
    tracing::info!("{}: writing brief", request.key);
    let run = pipeline.generate_brief(request).await;
    let mut state = shared.lock_state().await;
    let stored = review::store_brief(&mut state, request, &run, Utc::now());
    shared.publish(&state);
    match (run.error, stored) {
        (_, true) => {
            tracing::info!("{}: brief written", request.key);
            None
        }
        (Some(error), false) => {
            tracing::warn!("{}: brief failed: {error}", request.key);
            Some(error)
        }
        (None, false) => {
            tracing::info!("{}: brief not stored (superseded)", request.key);
            None
        }
    }
}

/// End a job: leave the in-flight set, free the concurrency slot, and only
/// then wake the drainer. The order matters: the drainer starts the next job
/// only when it sees a free slot, and goes back to sleep otherwise — woken
/// before the slot is free, it would leave queued jobs waiting for some
/// later, unrelated wake-up.
async fn finish_job(shared: &Arc<Shared>, job: &Job, permit: tokio::sync::OwnedSemaphorePermit) {
    {
        let mut rt = shared.runtime.lock().await;
        rt.in_flight.remove(&job.key);
    }
    drop(permit);
    shared.work_available.notify_one();
}

// ------------------------------------------------------------- unit tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only DST time zones (no tz database needed): one standard and
    /// one daylight offset, daylight time in effect for UTC instants in
    /// `[dst_start, dst_end)`.
    mod dst {
        use chrono::{
            FixedOffset, MappedLocalTime, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone,
        };

        #[derive(Debug)]
        pub struct Rules {
            std_secs: i32,
            dst_secs: i32,
            /// (y, m, d, h) UTC of the spring-forward instant.
            dst_start: (i32, u32, u32, u32),
            /// (y, m, d, h) UTC of the fall-back instant.
            dst_end: (i32, u32, u32, u32),
        }

        /// US Eastern 2026: 02:00 EST → 03:00 EDT on Mar 8 (07:00Z),
        /// 02:00 EDT → 01:00 EST on Nov 1 (06:00Z).
        pub static EASTERN_2026: Rules = Rules {
            std_secs: -5 * 3600,
            dst_secs: -4 * 3600,
            dst_start: (2026, 3, 8, 7),
            dst_end: (2026, 11, 1, 6),
        };

        /// A midnight-transition zone (Chile-like, southern hemisphere):
        /// 00:00 -04 → 01:00 -03 on Sep 6 2026 (04:00Z), so local midnight
        /// does not exist that day; 00:00 -03 → 23:00 -04 on Apr 5 2026
        /// (03:00Z), so 23:00–24:00 on Apr 4 repeats.
        pub static MIDNIGHT_2026: Rules = Rules {
            std_secs: -4 * 3600,
            dst_secs: -3 * 3600,
            dst_start: (2026, 9, 6, 4),
            dst_end: (2026, 4, 5, 3),
        };

        #[derive(Debug, Clone, Copy)]
        pub struct Zone(pub &'static Rules);

        #[derive(Debug, Clone, Copy)]
        pub struct ZoneOffset {
            zone: &'static Rules,
            fixed: FixedOffset,
        }

        impl Offset for ZoneOffset {
            fn fix(&self) -> FixedOffset {
                self.fixed
            }
        }

        fn utc((y, m, d, h): (i32, u32, u32, u32)) -> NaiveDateTime {
            NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, 0, 0)
                .unwrap()
        }

        impl Zone {
            fn offset(&self, secs: i32) -> ZoneOffset {
                ZoneOffset {
                    zone: self.0,
                    fixed: FixedOffset::east_opt(secs).unwrap(),
                }
            }
            fn is_dst(&self, at: &NaiveDateTime) -> bool {
                let (start, end) = (utc(self.0.dst_start), utc(self.0.dst_end));
                if start < end {
                    start <= *at && *at < end
                } else {
                    // Southern hemisphere: DST spans the new year.
                    *at >= start || *at < end
                }
            }
        }

        impl TimeZone for Zone {
            type Offset = ZoneOffset;

            fn from_offset(offset: &ZoneOffset) -> Self {
                Zone(offset.zone)
            }

            fn offset_from_local_date(&self, local: &NaiveDate) -> MappedLocalTime<ZoneOffset> {
                self.offset_from_local_datetime(&local.and_time(NaiveTime::MIN))
            }

            fn offset_from_local_datetime(
                &self,
                local: &NaiveDateTime,
            ) -> MappedLocalTime<ZoneOffset> {
                // Earlier instant first: daylight (larger) offset, then std.
                let valid: Vec<ZoneOffset> = [self.0.dst_secs, self.0.std_secs]
                    .into_iter()
                    .map(|secs| self.offset(secs))
                    .filter(|o| {
                        let instant =
                            *local - chrono::Duration::seconds(o.fixed.local_minus_utc().into());
                        self.offset_from_utc_datetime(&instant).fixed == o.fixed
                    })
                    .collect();
                match valid.as_slice() {
                    [] => MappedLocalTime::None,
                    [one] => MappedLocalTime::Single(*one),
                    [first, second, ..] => MappedLocalTime::Ambiguous(*first, *second),
                }
            }

            fn offset_from_utc_date(&self, utc: &NaiveDate) -> ZoneOffset {
                self.offset_from_utc_datetime(&utc.and_time(NaiveTime::MIN))
            }

            fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> ZoneOffset {
                if self.is_dst(utc) {
                    self.offset(self.0.dst_secs)
                } else {
                    self.offset(self.0.std_secs)
                }
            }
        }
    }

    fn utc_at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    /// Every tick `expr` produces from `from` until `until`, by repeatedly
    /// asking for the next fire after the previous one (as the daemon does).
    fn ticks_between<Tz: chrono::TimeZone>(
        expr: &str,
        tz: &Tz,
        from: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Vec<DateTime<Utc>> {
        let mut ticks = Vec::new();
        let mut now = from;
        while let Some(tick) = next_schedule_tick_in(expr, now, tz) {
            assert!(tick > now, "tick {tick} not strictly after {now}");
            if tick > until {
                break;
            }
            ticks.push(tick);
            now = tick;
        }
        ticks
    }

    #[test]
    fn schedule_in_the_repeated_fall_back_hour_fires_exactly_once() {
        let tz = dst::Zone(&dst::EASTERN_2026);
        // 01:30 local happens twice on Nov 1 (05:30Z EDT, 06:30Z EST).
        let ticks = ticks_between(
            "30 1 * * *",
            &tz,
            utc_at(2026, 10, 31, 12, 0),
            utc_at(2026, 11, 2, 12, 0),
        );
        assert_eq!(
            ticks,
            [utc_at(2026, 11, 1, 5, 30), utc_at(2026, 11, 2, 6, 30)],
            "one deterministic fire (the first 01:30) on the fall-back day"
        );
        // Asked from inside the repeated hour (second pass, 01:10 EST), the
        // already-fired first 01:30 is not fired again: next is tomorrow.
        assert_eq!(
            next_schedule_tick_in("30 1 * * *", utc_at(2026, 11, 1, 6, 10), &tz),
            Some(utc_at(2026, 11, 2, 6, 30))
        );
        // A sub-hourly schedule across the fold never fires twice for one
        // wall-clock time and stays strictly increasing.
        let ticks = ticks_between(
            "*/30 * * * *",
            &tz,
            utc_at(2026, 11, 1, 4, 0),
            utc_at(2026, 11, 1, 8, 0),
        );
        let walls: Vec<_> = ticks
            .iter()
            .map(|t| t.with_timezone(&tz).naive_local())
            .collect();
        let mut unique = walls.clone();
        unique.dedup();
        assert_eq!(walls, unique, "no wall-clock time fires twice: {walls:?}");
    }

    #[test]
    fn schedule_in_the_skipped_spring_forward_hour_fires_once_after_the_gap() {
        let tz = dst::Zone(&dst::EASTERN_2026);
        // 02:30 local does not exist on Mar 8; it fires once, right after
        // the gap (03:30 EDT = 07:30Z), then normally the next day.
        let ticks = ticks_between(
            "30 2 * * *",
            &tz,
            utc_at(2026, 3, 7, 12, 0),
            utc_at(2026, 3, 9, 12, 0),
        );
        assert_eq!(
            ticks,
            [utc_at(2026, 3, 8, 7, 30), utc_at(2026, 3, 9, 6, 30)],
        );
    }

    #[test]
    fn schedule_survives_a_zone_whose_local_midnight_does_not_exist() {
        let tz = dst::Zone(&dst::MIDNIGHT_2026);
        // Sep 6 has no 00:00; a daily-at-midnight and a noon schedule must
        // not panic and must still fire once per day.
        let ticks = ticks_between(
            "@daily",
            &tz,
            utc_at(2026, 9, 5, 12, 0),
            utc_at(2026, 9, 7, 12, 0),
        );
        assert_eq!(ticks.len(), 2, "{ticks:?}");
        assert_eq!(ticks[0], utc_at(2026, 9, 6, 4, 0), "right after the gap");
        assert_eq!(ticks[1], utc_at(2026, 9, 7, 3, 0));
        let noon = ticks_between(
            "0 12 * * *",
            &tz,
            utc_at(2026, 9, 5, 18, 0),
            utc_at(2026, 9, 6, 18, 0),
        );
        assert_eq!(noon, [utc_at(2026, 9, 6, 15, 0)]);
        // The repeated 23:00 hour on Apr 4 fires once.
        let late = ticks_between(
            "30 23 * * *",
            &tz,
            utc_at(2026, 4, 4, 12, 0),
            utc_at(2026, 4, 5, 12, 0),
        );
        assert_eq!(late, [utc_at(2026, 4, 5, 2, 30)]);
    }

    /// A pid that is guaranteed dead: run `true` and wait for it to exit.
    fn dead_pid() -> u32 {
        let child = std::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut child = child;
        child.wait().unwrap();
        pid
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "prx-pidguard-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn acquire_writes_pid_file_and_drop_removes_it() {
        let d = dir("basic");
        let guard = PidGuard::acquire(&d).unwrap();
        assert_eq!(guard.pid(), std::process::id());
        assert_eq!(read_pid(&d.join("daemon.pid")), Some(std::process::id()));
        drop(guard);
        assert!(!d.join("daemon.pid").exists());
    }

    #[test]
    fn acquire_fails_while_another_live_process_owns_the_file() {
        let d = dir("running");
        // A live foreign process: sleep briefly.
        let mut sleeper = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let pid = sleeper.id();
        std::fs::write(d.join("daemon.pid"), format!("{pid}\n")).unwrap();
        let err = PidGuard::acquire(&d).unwrap_err();
        assert!(
            matches!(err, PidError::AlreadyRunning(p) if p == pid),
            "{err}"
        );
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    #[test]
    fn stale_pid_file_is_reclaimed() {
        let d = dir("stale");
        let dead = dead_pid();
        std::fs::write(d.join("daemon.pid"), format!("{dead}\n")).unwrap();
        let guard = PidGuard::acquire(&d).unwrap();
        assert_eq!(read_pid(&d.join("daemon.pid")), Some(std::process::id()));
        drop(guard);
    }

    /// Backdate a pid file, as if it was written before its pid was reused.
    fn backdate(path: &Path, by: Duration) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - by)
            .unwrap();
    }

    #[test]
    fn process_start_time_reads_this_process() {
        let started = process_start_time(std::process::id()).expect("start time");
        let now = std::time::SystemTime::now();
        assert!(
            started <= now + PID_FILE_START_SLACK,
            "{started:?} > {now:?}"
        );
        assert!(now.duration_since(started).unwrap() < Duration::from_secs(24 * 3600));
        assert_eq!(process_start_time(dead_pid()), None);
    }

    /// After a reboot the pid in a leftover file can belong to an unrelated
    /// process that started later. That file names no daemon: it must not
    /// block a start (or be signalled by `daemon stop`), and is reclaimed.
    #[test]
    fn pid_file_whose_pid_was_reused_is_reclaimed() {
        let d = dir("reused");
        let path = d.join("daemon.pid");
        let mut sleeper = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let pid = sleeper.id();
        std::fs::write(&path, format!("{pid}\n")).unwrap();
        assert_eq!(pid_file_owner(&path), Some(pid), "a fresh file names it");

        backdate(&path, Duration::from_secs(600));
        assert_eq!(pid_file_owner(&path), None, "written before it started");
        let guard = PidGuard::acquire(&d).unwrap();
        assert_eq!(read_pid(&path), Some(std::process::id()));
        drop(guard);

        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    #[test]
    fn unreadable_pid_file_is_reclaimed() {
        let d = dir("junk");
        std::fs::write(d.join("daemon.pid"), "not a pid at all").unwrap();
        let guard = PidGuard::acquire(&d).unwrap();
        assert_eq!(read_pid(&d.join("daemon.pid")), Some(std::process::id()));
        drop(guard);
    }

    #[test]
    fn drop_does_not_remove_a_successors_pid_file() {
        let d = dir("successor");
        let guard = PidGuard::acquire(&d).unwrap();
        // Simulate a successor overwriting the file before our drop.
        let mut sleeper = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        std::fs::write(d.join("daemon.pid"), format!("{}\n", sleeper.id())).unwrap();
        drop(guard);
        assert_eq!(read_pid(&d.join("daemon.pid")), Some(sleeper.id()));
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    /// A pid file can only ever name one process. Zero and values that go
    /// negative as a `pid_t` mean "my process group" / "every process" to
    /// kill(2); read as a pid they would look like a running daemon (so
    /// none could start) and `daemon stop` would signal all of those.
    #[test]
    fn pid_file_values_that_name_no_single_process_read_as_no_pid() {
        let d = dir("badpid");
        let path = d.join("daemon.pid");
        for junk in ["0", "4294967295", "2147483648", "-1", "", "12 34"] {
            std::fs::write(&path, format!("{junk}\n")).unwrap();
            assert_eq!(read_pid(&path), None, "{junk:?}");
        }
        std::fs::write(&path, "2147483647\n").unwrap();
        assert_eq!(read_pid(&path), Some(i32::MAX as u32));
        std::fs::write(&path, "  77 \n").unwrap();
        assert_eq!(read_pid(&path), Some(77));

        // The liveness probe itself refuses them too, whatever the caller.
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(0));
        assert!(!process_alive(u32::MAX));
        assert!(!process_alive(i32::MAX as u32 + 1));
    }

    #[test]
    fn pid_file_naming_no_single_process_is_reclaimed() {
        for (tag, junk) in [("zero", "0"), ("minus-one", "4294967295")] {
            let d = dir(tag);
            std::fs::write(d.join("daemon.pid"), format!("{junk}\n")).unwrap();
            let guard = PidGuard::acquire(&d).unwrap();
            assert_eq!(read_pid(&d.join("daemon.pid")), Some(std::process::id()));
            drop(guard);
            assert!(!d.join("daemon.pid").exists());
        }
    }

    /// `prx daemon start` reports why its daemon child died: the last line
    /// the child printed in this start, not what earlier starts left in the
    /// shared stderr log.
    #[test]
    fn startup_error_is_the_last_line_this_start_printed() {
        let d = dir("stderr");
        let log = d.join("daemon-stderr.log");
        let earlier = "error: an older failure\n";
        std::fs::write(&log, earlier).unwrap();
        let from = earlier.len() as u64;
        assert_eq!(startup_error(&log, from), None, "nothing printed yet");

        std::fs::write(
            &log,
            format!("{earlier}warning: something minor\nerror: failed to load PR state\n\n"),
        )
        .unwrap();
        assert_eq!(
            startup_error(&log, from).as_deref(),
            Some("failed to load PR state")
        );
        assert_eq!(
            startup_error(&log, 0).as_deref(),
            Some("failed to load PR state")
        );
        // A log that shrank (rotated away) or is gone has nothing to report.
        assert_eq!(startup_error(&log, 10_000), None);
        assert_eq!(startup_error(&d.join("missing.log"), 0), None);
    }

    // ---------------------------------------- queue (D6)

    /// A `Shared` over a scratch data dir watching `org/one`, with nothing
    /// tracked and no usable gh or agent (the queue tests need neither).
    fn queue_shared(tag: &str, max_concurrent: u32) -> Arc<Shared> {
        let d = dir(tag);
        let config = Config::parse(
            &format!(
                "defaults:\n  max_concurrent_reviews: {max_concurrent}\nrepos:\n  - name: org/one\n"
            ),
            &d.join("config.yml"),
        )
        .unwrap();
        let deps = Deps {
            gh: GhCli::with_binary("/nonexistent/gh"),
            adapter: EngineAdapter::default(),
            notifier: MenubarDeferringNotifier::wrapping(CommandNotifier),
            config_path: None,
            store: StateStore::new(d.join("state.json")),
            history_path: d.join("history.jsonl"),
            data_dir: d,
            opener: Arc::new(SystemOpener),
        };
        Arc::new(Shared::new(deps, config, "token".into(), SchedulerOptions::default()).unwrap())
    }

    fn job(number: u64, due: DateTime<Utc>) -> Job {
        Job {
            key: format!("org/one#{number}"),
            repo: "org/one".into(),
            due,
            force: false,
            overrides: ReviewOverrides::default(),
            confirmed: false,
        }
    }

    /// Enqueue dedups by PR key: a second plain request for a queued PR
    /// adds nothing, a forced one upgrades the queued job in place, and a
    /// repo this daemon does not watch never enters the queue.
    #[tokio::test]
    async fn enqueue_dedups_by_key_and_drops_unwatched_repos() {
        let shared = queue_shared("enqueue", 1);
        let now = Utc::now();
        let later = now + chrono::Duration::seconds(60);

        assert_eq!(shared.enqueue(vec![job(1, now)]).await, ["org/one#1"]);
        assert!(shared.enqueue(vec![job(1, later)]).await.is_empty());
        assert_eq!(shared.queue_stats().await, (1, 0));

        let forced = Job {
            force: true,
            ..job(1, later)
        };
        assert_eq!(shared.enqueue(vec![forced.clone()]).await, ["org/one#1"]);
        assert!(shared.enqueue(vec![forced]).await.is_empty());
        assert_eq!(shared.queue_stats().await, (1, 0));

        let unwatched = Job {
            key: "org/other#1".into(),
            repo: "org/other".into(),
            ..job(1, now)
        };
        assert!(shared.enqueue(vec![unwatched]).await.is_empty());
        assert_eq!(shared.queued_keys().await, ["org/one#1"]);
    }

    /// The queue reports oldest-due first, whatever the insertion order.
    #[tokio::test]
    async fn queued_keys_are_ordered_oldest_due_first() {
        let shared = queue_shared("order", 1);
        let now = Utc::now();
        let at = |secs| now + chrono::Duration::seconds(secs);
        shared
            .enqueue(vec![job(3, at(30)), job(1, at(10)), job(2, at(20))])
            .await;
        assert_eq!(
            shared.queued_keys().await,
            ["org/one#1", "org/one#2", "org/one#3"]
        );
    }

    /// The concurrency cap is the largest `max_concurrent_reviews` in the
    /// config at start, and never below one.
    #[tokio::test]
    async fn concurrency_cap_is_sized_from_the_startup_config() {
        assert_eq!(queue_shared("cap1", 1).max_concurrent, 1);
        let three = queue_shared("cap3", 3);
        assert_eq!(three.max_concurrent, 3);
        assert_eq!(three.semaphore.available_permits(), 3);
    }

    fn parsed(yaml: &str) -> Config {
        Config::parse(yaml, Path::new("config.yml")).unwrap()
    }

    /// The revision starts at 1, goes up once per applied config that
    /// differs from the running one, and stays put for an identical one.
    #[tokio::test]
    async fn config_revision_bumps_only_on_a_different_config() {
        let shared = queue_shared("revision", 1);
        let start = shared.config_revision();
        assert_eq!(start.config_revision, Some(1));
        assert!(start.restart_required.is_empty());

        let same = shared.live().config.clone();
        let summary = shared.apply_config(same).await.unwrap();
        assert!(!summary.config_changed);
        assert_eq!(shared.config_revision().config_revision, Some(1));

        let summary = shared
            .apply_config(parsed(
                "defaults:\n  max_concurrent_reviews: 1\n  poll_interval_minutes: 7\nrepos:\n  - name: org/one\n",
            ))
            .await
            .unwrap();
        assert!(summary.config_changed);
        let next = shared.config_revision();
        assert_eq!(next.config_revision, Some(2));
        assert!(next.config_loaded_at >= start.config_loaded_at);

        // A rejected config changes nothing.
        assert!(shared
            .apply_config(parsed(
                "defaults:\n  poll_interval_minutes: 0\nrepos:\n  - name: org/one\n"
            ))
            .await
            .is_err());
        assert_eq!(shared.config_revision().config_revision, Some(2));
    }

    /// A new `max_concurrent_reviews` cannot resize the running semaphore:
    /// it is reported as waiting for a restart until the config matches the
    /// running cap again.
    #[tokio::test]
    async fn concurrency_change_is_reported_as_restart_required() {
        let shared = queue_shared("restart", 1);
        shared
            .apply_config(parsed(
                "defaults:\n  max_concurrent_reviews: 3\nrepos:\n  - name: org/one\n",
            ))
            .await
            .unwrap();
        assert_eq!(
            shared.config_revision().restart_required,
            ["max_concurrent_reviews"]
        );
        assert_eq!(shared.max_concurrent, 1);
        shared
            .apply_config(parsed(
                "defaults:\n  max_concurrent_reviews: 1\nrepos:\n  - name: org/one\n",
            ))
            .await
            .unwrap();
        assert!(shared.config_revision().restart_required.is_empty());
    }

    /// A reload polls a repo now when its interval changed or it came back
    /// from `off`; other edits keep its planned poll.
    #[tokio::test]
    async fn reload_reschedules_changed_interval_and_reactivated_repos() {
        let shared = queue_shared("reschedule", 1);
        let later = Utc::now() + chrono::Duration::minutes(30);
        async fn plan(shared: &Shared, at: DateTime<Utc>) {
            shared
                .runtime
                .lock()
                .await
                .next_poll
                .insert("org/one".into(), at);
        }
        async fn planned(shared: &Shared) -> Option<DateTime<Utc>> {
            shared
                .runtime
                .lock()
                .await
                .next_poll
                .get("org/one")
                .copied()
        }

        // A notification edit keeps the plan.
        plan(&shared, later).await;
        shared
            .apply_config(parsed(
                "defaults:\n  max_concurrent_reviews: 1\n  notifications:\n    enabled: false\nrepos:\n  - name: org/one\n",
            ))
            .await
            .unwrap();
        assert_eq!(planned(&shared).await, Some(later));

        // A new interval drops it: the next pass polls now.
        shared
            .apply_config(parsed(
                "defaults:\n  max_concurrent_reviews: 1\n  poll_interval_minutes: 2\nrepos:\n  - name: org/one\n",
            ))
            .await
            .unwrap();
        assert_eq!(planned(&shared).await, None);

        // Off keeps the stale plan (an off repo is not polled) …
        plan(&shared, later).await;
        shared
            .apply_config(parsed(
                "defaults:\n  max_concurrent_reviews: 1\n  poll_interval_minutes: 2\nrepos:\n  - name: org/one\n    review_mode: \"off\"\n",
            ))
            .await
            .unwrap();
        assert_eq!(planned(&shared).await, Some(later));
        // … and switching back on drops it.
        shared
            .apply_config(parsed(
                "defaults:\n  max_concurrent_reviews: 1\n  poll_interval_minutes: 2\nrepos:\n  - name: org/one\n    review_mode: monitor\n",
            ))
            .await
            .unwrap();
        assert_eq!(planned(&shared).await, None);
    }

    /// `check_config_file` reports what it did: applied for new valid
    /// content, unchanged for content already running, rejected (again)
    /// for a broken file, and no file when the daemon watches none.
    #[tokio::test]
    async fn check_config_file_reports_its_outcome() {
        assert_eq!(
            queue_shared("nofile", 1).check_config_file().await,
            ConfigCheck::NoFile
        );
        let d = dir("check");
        let path = d.join("config.yml");
        let base = "defaults:\n  max_concurrent_reviews: 1\nrepos:\n  - name: org/one\n";
        std::fs::write(&path, base).unwrap();
        let deps = Deps {
            gh: GhCli::with_binary("/nonexistent/gh"),
            adapter: EngineAdapter::default(),
            notifier: MenubarDeferringNotifier::wrapping(CommandNotifier),
            config_path: Some(path.clone()),
            store: StateStore::new(d.join("state.json")),
            history_path: d.join("history.jsonl"),
            data_dir: d,
            opener: Arc::new(SystemOpener),
        };
        let shared = Arc::new(
            Shared::new(deps, parsed(base), "t".into(), SchedulerOptions::default()).unwrap(),
        );
        // First look: same content as the startup config.
        assert_eq!(shared.check_config_file().await, ConfigCheck::Unchanged);

        std::fs::write(&path, format!("{base}  - name: org/two\n")).unwrap();
        match shared.check_config_file().await {
            ConfigCheck::Applied(summary) => assert_eq!(summary.added, ["org/two"]),
            other => panic!("expected applied, got {other:?}"),
        }
        assert_eq!(shared.config_revision().config_revision, Some(2));
        assert_eq!(shared.check_config_file().await, ConfigCheck::Unchanged);

        std::fs::write(&path, "defaults: [broken\n").unwrap();
        assert!(matches!(
            shared.check_config_file().await,
            ConfigCheck::Rejected(_)
        ));
        // Still broken on the next look, without re-parsing.
        assert!(matches!(
            shared.check_config_file().await,
            ConfigCheck::Rejected(_)
        ));
        assert_eq!(shared.config_revision().config_revision, Some(2));
    }

    /// A finished job gives its concurrency slot back before the drainer is
    /// woken, and leaves the in-flight set.
    #[tokio::test]
    async fn finishing_a_job_frees_its_slot_before_waking_the_drainer() {
        let shared = queue_shared("finish", 1);
        let job = job(1, Utc::now());
        let permit = shared.semaphore.clone().try_acquire_owned().unwrap();
        shared
            .runtime
            .lock()
            .await
            .in_flight
            .insert(job.key.clone());
        assert_eq!(shared.semaphore.available_permits(), 0);

        finish_job(&shared, &job, permit).await;

        assert_eq!(shared.semaphore.available_permits(), 1);
        assert!(!shared.is_in_flight(&job.key).await);
        tokio::time::timeout(Duration::from_secs(1), shared.work_available.notified())
            .await
            .expect("the drainer must be woken");
    }

    /// A job that panics still leaves the in-flight set and frees its slot,
    /// and the drainer is woken: the PR can be queued again without a
    /// daemon restart.
    #[tokio::test]
    async fn a_panicking_job_leaves_the_in_flight_set() {
        let shared = queue_shared("panic", 1);
        let job = job(1, Utc::now());
        let permit = shared.semaphore.clone().try_acquire_owned().unwrap();
        shared
            .runtime
            .lock()
            .await
            .in_flight
            .insert(job.key.clone());
        assert!(shared.enqueue(vec![job.clone()]).await.is_empty());

        let run = async move {
            let _permit = permit;
            panic!("review job panicked (expected by this test)");
        };
        supervise_job(shared.clone(), job.key.clone(), run).await;

        assert_eq!(shared.semaphore.available_permits(), 1);
        assert!(!shared.is_in_flight(&job.key).await);
        tokio::time::timeout(Duration::from_secs(1), shared.work_available.notified())
            .await
            .expect("the drainer must be woken");
        assert_eq!(shared.enqueue(vec![job.clone()]).await, [job.key]);
    }

    /// With a cap of one, the drainer works through a long queue without
    /// ever stalling: each finished job hands its slot to the next. The
    /// jobs are for untracked PRs, so each ends at once ("no longer due").
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn drainer_empties_a_long_queue_through_a_single_slot() {
        let shared = queue_shared("drain", 1);
        let now = Utc::now();
        let jobs: Vec<Job> = (1..=400).map(|n| job(n, now)).collect();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let drainer = tokio::spawn(drain_loop(shared.clone(), shutdown_rx));
        assert_eq!(shared.enqueue(jobs).await.len(), 400);

        let deadline = Instant::now() + Duration::from_secs(30);
        while shared.queue_stats().await != (0, 0) {
            assert!(
                Instant::now() < deadline,
                "the queue stalled at {:?} (queued, in flight)",
                shared.queue_stats().await
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(shared.semaphore.available_permits(), 1);
        shutdown_tx.send(true).unwrap();
        drainer.await.unwrap();
    }

    /// A review holds the state lock for its whole run. A poll pass waiting
    /// for that lock gives up when the daemon is told to stop, so a graceful
    /// stop does not wait out the agent.
    #[tokio::test]
    async fn scheduler_stops_while_a_poll_waits_for_the_state_lock() {
        let shared = queue_shared("stop-locked", 1);
        let held = shared.lock_state().await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let scheduler = tokio::spawn(scheduler_loop(shared.clone(), shutdown_rx));
        // The startup poll reaches the lock and waits there.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!scheduler.is_finished());
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), scheduler)
            .await
            .expect("the scheduler must not wait for the state lock")
            .unwrap();
        drop(held);
    }

    // ---------------------------------------- poll cadence (A7, D11)

    /// The one watched repo of a config with these `defaults:` lines.
    fn repo_with(defaults: &str) -> EffectiveRepo {
        let config = Config::parse(
            &format!("defaults:\n{defaults}repos:\n  - name: org/one\n"),
            Path::new("config.yml"),
        )
        .unwrap();
        LiveConfig::from_config(config).unwrap().repos.remove(0)
    }

    /// A successful poll schedules the next one a configured interval
    /// away, give or take 10 %; a failed poll retries after the plain
    /// interval; and no interval is ever shorter than a second.
    #[test]
    fn next_poll_is_one_interval_away_with_at_most_ten_percent_jitter() {
        let repo = repo_with("  poll_interval_minutes: 10\n");
        let now = Utc::now();
        let options = SchedulerOptions::default();
        let gaps: Vec<i64> = (0..500)
            .map(|_| (next_poll_after(&repo, now, options, true) - now).num_milliseconds())
            .collect();
        let (min, max) = (*gaps.iter().min().unwrap(), *gaps.iter().max().unwrap());
        assert!(min >= 540_000 && max <= 660_000, "{min}..{max} ms");
        assert!(
            max - min > 10_000,
            "the interval must be jittered: {min}..{max} ms"
        );

        // After a failed poll, and with jitter off: exactly the interval.
        let plain = chrono::Duration::minutes(10);
        assert_eq!(next_poll_after(&repo, now, options, false) - now, plain);
        let steady = SchedulerOptions {
            jitter: false,
            ..options
        };
        assert_eq!(next_poll_after(&repo, now, steady, true) - now, plain);

        let scaled_to_nothing = SchedulerOptions {
            interval_scale: 0.000_001,
            ..steady
        };
        assert_eq!(
            next_poll_after(&repo, now, scaled_to_nothing, true) - now,
            chrono::Duration::seconds(1)
        );
    }

    /// D11: a repo without a schedule enqueues on every poll. A scheduled
    /// repo never enqueues on sight: it is given its next tick and waits,
    /// fires once the tick has come, and — its schedule removed — goes
    /// back to the interval cadence with the tick forgotten.
    #[test]
    fn a_scheduled_repo_waits_for_its_tick_and_an_unscheduled_one_never_does() {
        let mut ticks = BTreeMap::new();
        let now = utc_at(2026, 6, 1, 12, 0);
        let plain = repo_with("");
        assert_eq!(
            review_cadence(&mut ticks, &plain, now),
            ReviewCadence::Interval
        );
        assert!(ticks.is_empty());

        let hourly = repo_with("  schedule: \"0 * * * *\"\n");
        assert_eq!(
            review_cadence(&mut ticks, &hourly, now),
            ReviewCadence::Waiting
        );
        let tick = ticks["org/one"];
        // The top of the next local hour, whatever this machine's zone is.
        assert!(
            tick > now && tick <= now + chrono::Duration::hours(1),
            "{tick}"
        );
        let just_before = tick - chrono::Duration::seconds(1);
        assert_eq!(
            review_cadence(&mut ticks, &hourly, just_before),
            ReviewCadence::Waiting
        );
        assert_eq!(
            review_cadence(&mut ticks, &hourly, tick),
            ReviewCadence::Tick
        );
        // The caller consumes the tick; until then a later pass still fires.
        let later = tick + chrono::Duration::minutes(5);
        assert_eq!(
            review_cadence(&mut ticks, &hourly, later),
            ReviewCadence::Tick
        );

        assert_eq!(
            review_cadence(&mut ticks, &plain, later),
            ReviewCadence::Interval
        );
        assert!(ticks.is_empty(), "a removed schedule forgets its tick");
    }

    #[test]
    fn newest_log_file_prefers_lexically_largest_date() {
        let d = dir("logs");
        assert_eq!(newest_log_file(&d), None);
        std::fs::write(d.join("prx.log.2026-09-01"), b"old").unwrap();
        std::fs::write(d.join("prx.log.2026-09-12"), b"new").unwrap();
        std::fs::write(d.join("prx.log.2026-09-12.tmp"), b"junk").unwrap();
        assert_eq!(newest_log_file(&d), Some(d.join("prx.log.2026-09-12")));
    }

    // ---------------------------------------- banner dedup (D3)

    /// `CommandNotifier` shells out, so delivery is only observable through
    /// a recording implementation.
    type Delivered = Arc<std::sync::Mutex<Vec<String>>>;

    #[derive(Default)]
    struct RecordingNotifier(Delivered);

    impl Notifier for RecordingNotifier {
        async fn notify(
            &self,
            title: &str,
            body: &str,
            _behavior: &TierBehavior,
        ) -> Result<(), NotifyError> {
            self.0.lock().unwrap().push(format!("{title}: {body}"));
            Ok(())
        }
    }

    fn deferring_notifier(
        liveness: &Arc<MenubarLiveness>,
        delivered: &Delivered,
    ) -> MenubarDeferringNotifier<RecordingNotifier> {
        MenubarDeferringNotifier {
            inner: RecordingNotifier(delivered.clone()),
            liveness: liveness.clone(),
        }
    }

    fn banner_behavior() -> TierBehavior {
        TierBehavior {
            banner: true,
            sound: None,
        }
    }

    #[tokio::test]
    async fn banner_suppressed_while_menubar_recently_seen() {
        let liveness = Arc::new(MenubarLiveness::default());
        let delivered: Delivered = Default::default();
        let notifier = deferring_notifier(&liveness, &delivered);

        liveness.note_seen();
        notifier
            .notify("prx", "org/repo#1 review passed", &banner_behavior())
            .await
            .unwrap();
        assert!(
            delivered.lock().unwrap().is_empty(),
            "a fresh menubar ping must suppress the daemon banner"
        );
    }

    #[tokio::test]
    async fn banner_delivered_once_the_liveness_window_expires() {
        let liveness = Arc::new(MenubarLiveness::default());
        let delivered: Delivered = Default::default();
        let notifier = deferring_notifier(&liveness, &delivered);

        // Backdate the announcement past MENUBAR_LIVENESS_WINDOW.
        let stale = Instant::now()
            .checked_sub(MENUBAR_LIVENESS_WINDOW + Duration::from_secs(1))
            .unwrap();
        *liveness.0.lock().unwrap() = Some(stale);
        notifier
            .notify("prx", "org/repo#1 review passed", &banner_behavior())
            .await
            .unwrap();
        assert_eq!(
            delivered.lock().unwrap().len(),
            1,
            "an expired menubar ping must not suppress the daemon banner"
        );
    }

    #[tokio::test]
    async fn banner_delivered_when_no_menubar_was_ever_seen() {
        let liveness = Arc::new(MenubarLiveness::default());
        let delivered: Delivered = Default::default();
        let notifier = deferring_notifier(&liveness, &delivered);

        notifier
            .notify("prx", "org/repo#1 review passed", &banner_behavior())
            .await
            .unwrap();
        assert_eq!(
            delivered.lock().unwrap().len(),
            1,
            "without any client announcement the daemon banners as before"
        );
    }
}
