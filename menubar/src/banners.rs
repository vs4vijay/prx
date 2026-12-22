//! Client-side native notifications (spec prx/menu-bar-shell: "Native
//! notifications mapped from tiers").
//!
//! The shell raises macOS banners for NEW history events whose configured
//! tier has `banner: true` — reading the SAME config the daemon uses
//! (`prx::config` through `prx::paths`, so the `PRX_CONFIG` override is
//! honored identically). The client never re-derives tiers; if the config
//! cannot be read it falls back to the documented built-in defaults and logs
//! that. `silent`-tier events (merges, closes, skips by default) never
//! banner — the scenario "a merge produces no banner" is decided purely by
//! the tier table.
//!
//! Delta detection is an in-memory watermark over the history timestamps:
//! on cold start the existing backlog is marked seen WITHOUT bannering (the
//! daemon already raised those banners when the events happened), and only
//! strictly-newer entries fire. The watermark is deliberately not persisted:
//! losing it on restart costs nothing because the daemon re-banners its own
//! events. A burst coalesces to at most [`MAX_BANNERS_PER_TICK`] banners —
//! same-PR events join into one summary, and the tail folds into a single
//! "… more events" banner.
//!
//! Delivery (design A7): from PRX.app with notifications allowed, banners
//! are posted through `UNUserNotificationCenter` ([`crate::notify_center`]),
//! so the sender is "PRX" and a click opens the PR; when the user turned PRX
//! notifications off, nothing is shown. Otherwise (bare binary, prompt not
//! answered, or a bundle macOS will not validate) the fallback below applies.
//!
//! The fallback mirrors the daemon's proven `osascript display notification`
//! path, with one honest upgrade: a raw (non-bundle) binary cannot attach a
//! click action to `display notification`, so when `terminal-notifier` is on
//! PATH it is preferred and its click-through opens the PR on GitHub in the
//! repo's configured browser ([`crate::browser`]: `-open <url>` for the
//! system handler, `-execute` with a fully single-quoted command for an app
//! or command template). Without it banners are click-less (documented
//! limitation).
//!
//! GUARD: [`deliver`] spawns subprocesses and must only be called from the
//! poller thread (`poller::poll_loop`) — never from the GUI thread.

use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{DateTime, Utc};

use prx::config::Browser;
use prx::config::Config;
use prx::history::HistoryEntry;
use prx::ipc::EffectiveConfig;
use prx::notify::{NotifyEvent, Tier, TierBehavior};
use prx::paths;
use prx::state::Verdict;

/// At most this many banners are spawned per poll tick; a burst coalesces
/// instead of stacking (task 4.6: ~3 per tick).
pub const MAX_BANNERS_PER_TICK: usize = 3;

/// Cap for the folded burst banner so a backlog burst cannot produce a
/// banner wider than the screen.
const MAX_AGGREGATE_CHARS: usize = 200;

/// One planned banner: pure data, fully decided before any subprocess runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Banner {
    /// PR key the event names (`org/repo#13`); empty for the burst
    /// aggregate banner.
    pub key: String,
    pub title: String,
    pub body: String,
    /// Sound name from the tier table, when the tier sets one.
    pub sound: Option<String>,
    /// GitHub web URL for click-through.
    pub url: Option<String>,
    /// The PRX window page a click opens instead of `url` (a failed review
    /// opens its PR's details page, where the reason is; the burst
    /// aggregate opens History). Honoured when PRX.app posts the banner
    /// itself ([`crate::notify_center`]); the terminal-notifier fallback
    /// can only open `url`.
    pub page: Option<String>,
}

/// Banner length of a failure reason: the core's own cap for banners (the
/// stored reason is longer, `prx::failure::FAILURE_MAX_CHARS`).
const FAILURE_REASON_CHARS: usize = prx::failure::BANNER_MAX_CHARS;

/// The body of a failed review's banner: the daemon's reason on one line,
/// cut on a character boundary, or a pointer to PRX when an older daemon
/// recorded none.
pub fn failure_summary(reason: Option<&str>) -> String {
    match reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        Some(reason) => format!(
            "Review failed: {}",
            crate::model::truncate_summary(reason, FAILURE_REASON_CHARS)
        ),
        None => "Review failed. Open PRX for details.".to_string(),
    }
}

/// The daemon's event → notification wiring (machine.rs), mirrored from the
/// history record the daemon wrote for that event: a `changes_requested`
/// verdict is the blocking event, any other completed review is the approved
/// one (comment-only shares the approved state — there is no separate
/// reviewed_comment_only state, machine.rs §review_completed).
fn notify_event(entry: &HistoryEntry) -> Option<NotifyEvent> {
    Some(match entry {
        HistoryEntry::ReviewCompleted { verdict, .. } => match verdict {
            Verdict::ChangesRequested => NotifyEvent::ReviewCompleteBlocking,
            Verdict::Approved | Verdict::CommentOnly => NotifyEvent::ReviewCompleteApproved,
        },
        HistoryEntry::ReviewStarted { .. } => NotifyEvent::ReviewStarted,
        HistoryEntry::ReviewFailed { .. } => NotifyEvent::Failure,
        HistoryEntry::ReviewSkipped { .. } => NotifyEvent::Skipped,
        HistoryEntry::PrMerged { .. } => NotifyEvent::Merged,
        HistoryEntry::PrClosed { .. } => NotifyEvent::Closed,
        HistoryEntry::NewCommits { .. } => NotifyEvent::NewCommits,
        HistoryEntry::NewPr { .. } => NotifyEvent::NewPr,
        // An on-demand brief run (design B3) has no notification event, and
        // a newer daemon's event is not one this build can name.
        HistoryEntry::Brief { .. } | HistoryEntry::Unknown => return None,
    })
}

/// The configured tier for one history entry (event mapping + the entry's
/// repo's effective `notifications` mapping — org/repo overrides included —
/// exactly what the daemon's effect executor consults).
fn tier_of(entry: &HistoryEntry, event: NotifyEvent, config: &Config) -> Tier {
    config.notifications_for(entry.repo()).tier_for(event)
}

fn tier_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Urgent => "urgent",
        Tier::Informational => "informational",
        Tier::Silent => "silent",
    }
}

fn pr_key(entry: &HistoryEntry) -> String {
    format!("{}#{}", entry.repo(), entry.number())
}

/// One-line event summary (the banner title carries the PR key, so the body
/// describes the event; wording follows the daemon's notification copy).
fn event_summary(entry: &HistoryEntry) -> String {
    match entry {
        HistoryEntry::ReviewCompleted {
            verdict,
            blocking_count,
            nit_count,
            ..
        } => match verdict {
            Verdict::ChangesRequested => {
                format!(
                    "Changes requested: {}",
                    counted(*blocking_count, "blocking issue")
                )
            }
            Verdict::Approved => "Approved: no blocking issues".to_string(),
            Verdict::CommentOnly => {
                format!(
                    "Commented: {}, no blocking issues",
                    counted(*nit_count, "nit")
                )
            }
        },
        HistoryEntry::ReviewStarted { .. } => "Review started".to_string(),
        HistoryEntry::ReviewFailed { reason, .. } => failure_summary(reason.as_deref()),
        HistoryEntry::ReviewSkipped { reason, .. } => format!("Review skipped: {reason}"),
        HistoryEntry::PrMerged { .. } => "Merged".to_string(),
        HistoryEntry::PrClosed { .. } => "Closed".to_string(),
        HistoryEntry::NewCommits { .. } => "New commits: re-review pending".to_string(),
        HistoryEntry::NewPr { title, .. } => format!("New PR: {title}"),
        HistoryEntry::Brief { .. } => "Brief written".to_string(),
        HistoryEntry::Unknown => "Something happened".to_string(),
    }
}

/// "1 nit", "3 nits".
fn counted(n: u32, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// The banner decision for ONE event under the loaded config: `None` when the
/// event's tier does not banner. Logs the decision — the live-run evidence
/// that a silent-tier event was considered and skipped.
pub fn plan(entry: &HistoryEntry, config: &Config) -> Option<Banner> {
    let event = notify_event(entry)?;
    // Master switch (design D6): global, defaults-only, delivery-only — the
    // client raises nothing for ANY event while it is off.
    if !config.defaults.notifications.enabled {
        eprintln!(
            "prx-menubar: notify {} {} -> notifications disabled (defaults.notifications.enabled: false) -> no banner",
            pr_key(entry),
            event.config_key()
        );
        return None;
    }
    let tier = tier_of(entry, event, config);
    // The tier's banner, with the event's own sound (`notifications.sounds`,
    // or the ready event's built-in `Glass`) — what the daemon delivers.
    let behavior: TierBehavior = config
        .notifications_for(entry.repo())
        .behavior_for(event, &config.notification_tiers);
    eprintln!(
        "prx-menubar: notify {} {} -> tier {} -> {}",
        pr_key(entry),
        event.config_key(),
        tier_name(tier),
        if behavior.banner {
            "banner"
        } else {
            "no banner"
        }
    );
    if !behavior.banner {
        return None;
    }
    let key = pr_key(entry);
    // A failed review has nothing to read on GitHub: its click opens the
    // PR's page in the PRX window, which shows why it failed.
    let page = matches!(entry, HistoryEntry::ReviewFailed { .. })
        .then(|| crate::settings::assets::pr_page(&key));
    Some(Banner {
        title: format!("PRX — {key}"),
        body: event_summary(entry),
        sound: behavior.sound.clone(),
        url: crate::actions::github_url(&key).ok(),
        page,
        key,
    })
}

/// Delta detector over `GET /history` payloads (newest first). In-memory
/// only: cold start marks the backlog seen without bannering it.
pub struct BannerTracker {
    /// Whether the first loaded history has been seen (its backlog is not
    /// news). Kept apart from the watermark: on a fresh install the first
    /// history is empty, and the first event after it is news.
    primed: bool,
    /// Timestamp of the newest entry already decided; `None` while no
    /// history entry has been seen at all.
    watermark: Option<DateTime<Utc>>,
}

impl Default for BannerTracker {
    fn default() -> Self {
        BannerTracker::new()
    }
}

impl BannerTracker {
    pub fn new() -> BannerTracker {
        BannerTracker {
            primed: false,
            watermark: None,
        }
    }

    /// Feed one poll whose history may not have loaded
    /// ([`crate::poller::Snapshot::loaded_history`]). `None` (a failed
    /// `GET /history`) changes nothing and raises nothing: it must not
    /// prime the tracker as if there were no history, or the next good
    /// poll's backlog would banner.
    pub fn update_loaded(
        &mut self,
        history: Option<&[HistoryEntry]>,
        config: &Config,
    ) -> Vec<Banner> {
        match history {
            Some(history) => self.update(history, config),
            None => Vec::new(),
        }
    }

    /// Feed one poll's history (newest first, as `GET /history` returns) and
    /// get the banners to raise. An empty slice never moves the watermark
    /// backwards.
    pub fn update(&mut self, history: &[HistoryEntry], config: &Config) -> Vec<Banner> {
        let newest = history.first().map(HistoryEntry::ts);
        if !self.primed {
            // Cold start: the backlog predates this shell run — mark it seen
            // silently (per-entry decisions logged as the live evidence) and
            // banner nothing.
            self.primed = true;
            self.watermark = newest;
            let mut counts = [0usize; 3];
            for entry in history {
                let Some(event) = notify_event(entry) else {
                    continue;
                };
                let tier = tier_of(entry, event, config);
                eprintln!(
                    "prx-menubar: notifications backlog: {} -> {} (marked seen, no banner)",
                    pr_key(entry),
                    tier_name(tier)
                );
                counts[tier as usize] += 1;
            }
            eprintln!(
                "prx-menubar: notifications cold start: {} backlog event(s) marked seen, \
                 0 banners (urgent: {}, informational: {}, silent: {}){}",
                history.len(),
                counts[Tier::Urgent as usize],
                counts[Tier::Informational as usize],
                counts[Tier::Silent as usize],
                newest
                    .map(|ts| format!("; watermark = {ts}"))
                    .unwrap_or_else(|| "; no history yet".to_string())
            );
            return Vec::new();
        }
        // Advance first so a delivery failure below cannot re-fire the same
        // events on the next poll (at-most-once per process lifetime; the
        // daemon re-banners anyway). With no entry seen yet (`None`, a
        // fresh install) every entry is newer.
        let seen = self.watermark;
        self.watermark = newest.max(seen);
        let fresh: Vec<HistoryEntry> = history
            .iter()
            .filter(|entry| Some(entry.ts()) > seen)
            .cloned()
            .collect();
        if fresh.is_empty() {
            return Vec::new();
        }
        let planned: Vec<Banner> = fresh.iter().filter_map(|e| plan(e, config)).collect();
        coalesce(planned)
    }
}

/// Coalesce a tick's banners into at most [`MAX_BANNERS_PER_TICK`]: events
/// for the same PR always join into one banner (summaries joined with " · ",
/// sound from the newest event), and when distinct PRs still exceed the cap
/// the tail folds into one aggregate banner.
fn coalesce(banners: Vec<Banner>) -> Vec<Banner> {
    // `banners` is newest first; keep the first occurrence's sound/url.
    let mut groups: Vec<Banner> = Vec::new();
    for mut banner in banners {
        match groups.iter_mut().find(|group| group.key == banner.key) {
            Some(group) => {
                group.body.push_str(" · ");
                group.body.push_str(&std::mem::take(&mut banner.body));
                // A failure among the PR's events keeps its window target.
                if group.page.is_none() {
                    group.page = banner.page.take();
                }
            }
            None => groups.push(banner),
        }
    }
    if groups.len() <= MAX_BANNERS_PER_TICK {
        return groups;
    }
    let tail = groups.split_off(MAX_BANNERS_PER_TICK - 1);
    let hidden = tail.len();
    let joined = tail
        .iter()
        .map(|banner| banner.body.as_str())
        .collect::<Vec<_>>()
        .join(" · ");
    groups.push(Banner {
        key: String::new(),
        title: "PRX".to_string(),
        body: truncate_chars(
            &format!("and {hidden} more events: {joined}"),
            MAX_AGGREGATE_CHARS,
        ),
        sound: None,
        url: None,
        // No single PR to open: the events are listed under History.
        page: Some("history".to_string()),
    });
    groups
}

/// Char-boundary-safe truncation with an ellipsis (mirrors the history
/// layer's finding-text cap).
fn truncate_chars(text: &str, max: usize) -> String {
    if max == 0 || text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('\u{2026}');
    out
}

/// Load the same config file the daemon uses (`PRX_CONFIG` honored via
/// `prx::paths`); on any failure fall back to the documented built-in tier
/// defaults and say so — the shell must never refuse to start over config.
fn load_config_from(path: &Path) -> Config {
    match Config::load(path) {
        Ok(config) => {
            eprintln!(
                "prx-menubar: notifications: config loaded from {}",
                path.display()
            );
            config
        }
        Err(error) => {
            eprintln!(
                "prx-menubar: notifications: config {} unreadable ({error}) — \
                 using built-in tier defaults",
                path.display()
            );
            Config::default()
        }
    }
}

/// The notification config as the poller sees it: loaded once, then
/// re-loaded whenever the config file's content changes, so a
/// `defaults.notifications.enabled` / tier edit saved from the settings
/// window (or by hand) applies on the next poll without restarting the
/// shell. Change detection hashes the content (not mtime and length: an
/// edit of the same length within the same second, `Glass` → `Basso`,
/// would slip past those); the file is small and read once per poll.
pub struct ConfigSource {
    path: PathBuf,
    stamp: Option<u64>,
    config: Config,
}

impl ConfigSource {
    /// The daemon's config path (`PRX_CONFIG` honored via `prx::paths`).
    pub fn new() -> ConfigSource {
        ConfigSource::at(paths::config_path())
    }

    pub fn at(path: PathBuf) -> ConfigSource {
        let stamp = file_stamp(&path);
        let config = load_config_from(&path);
        ConfigSource {
            path,
            stamp,
            config,
        }
    }

    /// The current config, re-read first when the file changed.
    pub fn current(&mut self) -> &Config {
        let stamp = file_stamp(&self.path);
        if stamp != self.stamp {
            eprintln!("prx-menubar: notifications: config file changed — reloading");
            self.stamp = stamp;
            self.config = load_config_from(&self.path);
        }
        &self.config
    }
}

impl Default for ConfigSource {
    fn default() -> Self {
        ConfigSource::new()
    }
}

fn file_stamp(path: &Path) -> Option<u64> {
    content_fingerprint(path)
}

/// A hash of `path`'s content, `None` when it cannot be read. Change
/// detection only (not security); shared with the poller's config watch.
pub fn content_fingerprint(path: &Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(hasher.finish())
}

/// Raise one banner for something the user just did (a menu action that
/// failed), unless notifications are switched off
/// (`defaults.notifications.enabled`). Spawns like [`deliver`]: call it from
/// the action's background thread, never the GUI thread.
pub fn deliver_unless_disabled(banner: &Banner) {
    let config = load_config_from(&paths::config_path());
    if !config.defaults.notifications.enabled {
        eprintln!(
            "prx-menubar: banner not raised (defaults.notifications.enabled: false): {} — {}",
            banner.title, banner.body
        );
        return;
    }
    deliver(std::slice::from_ref(banner), None);
}

/// Raise the banners. GUARD: poller thread only (module docs) — this spawns
/// one subprocess per banner and must never run on the GUI thread.
/// `effective` is the daemon's effective config view used to resolve each
/// PR's browser for click-through (`None` → system handler).
pub fn deliver(banners: &[Banner], effective: Option<&EffectiveConfig>) {
    if banners.is_empty() {
        return;
    }
    // Design A7: PRX.app posts its own banners (sender "PRX") when it runs
    // from its bundle and PRX notifications are allowed; a user who turned
    // them off gets none; otherwise the previous path below.
    if cfg!(target_os = "macos") {
        match crate::notify_center::current_route() {
            crate::notify_center::Route::Center => {
                for banner in banners {
                    eprintln!(
                        "prx-menubar: banner via UNUserNotificationCenter: {} — {} (sound: {}, \
                         click-through: {})",
                        banner.title,
                        banner.body,
                        banner.sound.as_deref().unwrap_or("none"),
                        banner.url.as_deref().unwrap_or("none"),
                    );
                    crate::notify_center::post(banner);
                }
                return;
            }
            crate::notify_center::Route::Drop => {
                for banner in banners {
                    eprintln!(
                        "prx-menubar: banner dropped (notifications are off for PRX in System \
                         Settings): {} — {}",
                        banner.title, banner.body
                    );
                }
                return;
            }
            crate::notify_center::Route::Fallback => {}
        }
    }
    // Decided once per tick: prefer click-through when terminal-notifier is
    // installed, else the daemon's plain osascript path.
    let click_through =
        cfg!(target_os = "macos") && paths::find_in_path("terminal-notifier").is_some();
    for banner in banners {
        let via = if cfg!(target_os = "macos") {
            if click_through {
                "terminal-notifier"
            } else {
                "osascript"
            }
        } else {
            "notify-send"
        };
        eprintln!(
            "prx-menubar: banner via {via}: {} — {} (sound: {}, click-through: {})",
            banner.title,
            banner.body,
            banner.sound.as_deref().unwrap_or("none"),
            banner.url.as_deref().unwrap_or("none"),
        );
        let outcome = if cfg!(target_os = "macos") {
            if click_through {
                let browser = match effective {
                    Some(view) => {
                        crate::browser::for_repo(view, crate::browser::repo_of(&banner.key))
                    }
                    None => Browser::System,
                };
                deliver_terminal_notifier(banner, &browser)
            } else {
                deliver_osascript(banner)
            }
        } else {
            deliver_notify_send(banner)
        };
        if let Err(error) = outcome {
            eprintln!("prx-menubar: banner delivery failed: {error}");
        }
    }
}

/// terminal-notifier's click-through args for `url` under `browser`: the
/// system handler uses `-open <url>` (no shell); an app or command template
/// uses `-execute` with the resolver's argv single-quoted for `/bin/sh -c`.
pub fn click_through_args(url: &str, browser: &Browser) -> [String; 2] {
    match browser {
        Browser::System => ["-open".into(), url.into()],
        other => [
            "-execute".into(),
            crate::browser::shell_command(&crate::browser::argv(other, url)),
        ],
    }
}

/// Click-through path: the PR opens in the configured browser when the
/// banner is clicked ([`click_through_args`]). Args are passed as separate
/// argv entries to terminal-notifier itself.
fn deliver_terminal_notifier(banner: &Banner, browser: &Browser) -> Result<(), String> {
    let mut command = Command::new("terminal-notifier");
    command.arg("-title").arg(&banner.title);
    command.arg("-message").arg(&banner.body);
    if let Some(sound) = &banner.sound {
        command.arg("-sound").arg(sound);
    }
    if let Some(url) = &banner.url {
        command.args(click_through_args(url, browser));
    }
    let output = command
        .output()
        .map_err(|e| format!("cannot run terminal-notifier: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "terminal-notifier exited with {status}: {}",
            String::from_utf8_lossy(&output.stderr).trim(),
            status = output.status
        ))
    }
}

/// The `osascript` arguments for one banner (the daemon's
/// `prx::notify` form): a fixed `on run argv` script given with `-e`, and
/// title, body, and sound as arguments of their own. The text is never part
/// of the script source: a body can hold a failure reason or a skip reason,
/// which must not be read as AppleScript.
fn osascript_args(banner: &Banner) -> Vec<String> {
    let sound = banner.sound.as_deref().filter(|s| !s.trim().is_empty());
    let display = match sound {
        Some(_) => {
            "display notification (item 2 of argv) with title (item 1 of argv) \
             sound name (item 3 of argv)"
        }
        None => "display notification (item 2 of argv) with title (item 1 of argv)",
    };
    let mut args: Vec<String> = ["-e", "on run argv", "-e", display, "-e", "end run", "--"]
        .map(String::from)
        .to_vec();
    args.push(banner.title.clone());
    args.push(banner.body.clone());
    args.extend(sound.map(String::from));
    args
}

/// Fallback (same mechanism as the daemon's `CommandNotifier`): osascript
/// `display notification`, plus the tier sound when set. A raw binary cannot
/// attach a click action here — banners are click-less (documented).
fn deliver_osascript(banner: &Banner) -> Result<(), String> {
    let args = osascript_args(banner);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_command("osascript", &args)
}

/// Non-macOS fallback mirroring the daemon's `CommandNotifier` (no
/// click-through); a missing binary fails softly like any delivery error.
fn deliver_notify_send(banner: &Banner) -> Result<(), String> {
    run_command(
        "notify-send",
        &[banner.title.as_str(), banner.body.as_str()],
    )
}

fn run_command(program: &str, args: &[&str]) -> Result<(), String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{program} exited with {status}: {}",
            String::from_utf8_lossy(&output.stderr).trim(),
            status = output.status
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic timestamps minutes apart (newest = highest `n`).
    /// 1767225600 = 2026-01-01T00:00:00Z.
    fn ts(n: u64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp_secs(1_767_225_600 + (n * 60) as i64).unwrap()
    }

    fn completed(
        n: u64,
        repo: &str,
        number: u64,
        verdict: Verdict,
        blocking: u32,
        nits: u32,
    ) -> HistoryEntry {
        HistoryEntry::ReviewCompleted {
            ts: ts(n),
            repo: repo.to_string(),
            number,
            title: "t".to_string(),
            author: "a".to_string(),
            agent: None,
            verdict,
            blocking_count: blocking,
            nit_count: nits,
            duration_seconds: None,
            blocking_texts: Vec::new(),
            brief: None,
            posted: None,
            usage: None,
            summary_usage: None,
        }
    }

    fn failed(n: u64, repo: &str, number: u64) -> HistoryEntry {
        HistoryEntry::ReviewFailed {
            ts: ts(n),
            repo: repo.to_string(),
            number,
            title: "t".to_string(),
            author: "a".to_string(),
            agent: None,
            usage: None,
            reason: None,
            kind: None,
        }
    }

    fn failed_because(n: u64, repo: &str, number: u64, why: &str) -> HistoryEntry {
        let mut entry = failed(n, repo, number);
        if let HistoryEntry::ReviewFailed { reason, .. } = &mut entry {
            *reason = Some(why.to_string());
        }
        entry
    }

    fn skipped(n: u64, repo: &str, number: u64) -> HistoryEntry {
        HistoryEntry::ReviewSkipped {
            ts: ts(n),
            repo: repo.to_string(),
            number,
            title: "t".to_string(),
            author: "a".to_string(),
            agent: None,
            reason: "diff too large".to_string(),
        }
    }

    fn merged(n: u64, repo: &str, number: u64) -> HistoryEntry {
        HistoryEntry::PrMerged {
            ts: ts(n),
            repo: repo.to_string(),
            number,
            title: "t".to_string(),
            author: "a".to_string(),
        }
    }

    fn closed(n: u64, repo: &str, number: u64) -> HistoryEntry {
        HistoryEntry::PrClosed {
            ts: ts(n),
            repo: repo.to_string(),
            number,
            title: "t".to_string(),
            author: "a".to_string(),
        }
    }

    fn new_commits(n: u64, repo: &str, number: u64) -> HistoryEntry {
        HistoryEntry::NewCommits {
            ts: ts(n),
            repo: repo.to_string(),
            number,
            title: "t".to_string(),
            author: "a".to_string(),
        }
    }

    #[test]
    fn blocking_review_maps_to_urgent_banner_with_sound_and_url() {
        let banner = plan(
            &completed(1, "org/repo", 13, Verdict::ChangesRequested, 2, 1),
            &Config::default(),
        )
        .expect("blocking reviews are urgent -> banner");
        assert_eq!(banner.key, "org/repo#13");
        assert_eq!(banner.title, "PRX — org/repo#13");
        assert_eq!(banner.sound.as_deref(), Some("Basso"));
        assert!(banner.body.contains("2 blocking"), "{}", banner.body);
        // Click-through target for the terminal-notifier path.
        assert_eq!(
            banner.url.as_deref(),
            Some("https://github.com/org/repo/pull/13")
        );
    }

    #[test]
    fn failed_review_maps_to_urgent_too() {
        let banner = plan(&failed(1, "org/repo", 7), &Config::default())
            .expect("on_failure defaults to urgent");
        assert_eq!(banner.key, "org/repo#7");
        assert_eq!(banner.sound.as_deref(), Some("Basso"));
        assert!(banner.body.contains("failed"), "{}", banner.body);
    }

    /// A failed review's banner says why (one line, cut on a character
    /// boundary), or points at PRX when the daemon recorded no reason; its
    /// click opens the PR's page in the window, not GitHub.
    #[test]
    fn failed_review_banner_carries_the_reason_and_opens_the_pr_page() {
        let config = Config::default();
        let banner = plan(
            &failed_because(1, "org/repo", 7, "engine `claude` not found\n  on PATH"),
            &config,
        )
        .unwrap();
        assert_eq!(
            banner.body,
            "Review failed: engine `claude` not found on PATH"
        );
        assert_eq!(
            banner.page,
            Some(crate::settings::assets::pr_page("org/repo#7"))
        );
        assert_eq!(
            banner.url.as_deref(),
            Some("https://github.com/org/repo/pull/7"),
            "the fallback notifier can only open a URL"
        );

        let plain = plan(&failed(1, "org/repo", 7), &config).unwrap();
        assert_eq!(plain.body, "Review failed. Open PRX for details.");
        assert_eq!(failure_summary(Some("  ")), plain.body);

        let long = "ü".repeat(300);
        let body = failure_summary(Some(&long));
        assert_eq!(
            body.chars().count(),
            "Review failed: ".chars().count() + FAILURE_REASON_CHARS
        );
        assert!(body.ends_with('\u{2026}'), "{body}");

        // Every other event keeps opening the PR on GitHub.
        let done = plan(
            &completed(1, "org/repo", 7, Verdict::ChangesRequested, 1, 0),
            &config,
        )
        .unwrap();
        assert_eq!(done.page, None);
    }

    /// A PR's coalesced banner keeps the failure's window target even when
    /// a newer event of the same PR leads it.
    #[test]
    fn a_coalesced_banner_keeps_the_failure_page() {
        let config = Config::default();
        let mut tracker = BannerTracker::new();
        assert!(tracker.update(&[], &config).is_empty());
        let banners = tracker.update(
            &[
                started(3, "org/repo", 7),
                failed_because(2, "org/repo", 7, "timed out"),
            ],
            &config,
        );
        assert_eq!(banners.len(), 1, "{banners:?}");
        assert_eq!(
            banners[0].page,
            Some(crate::settings::assets::pr_page("org/repo#7"))
        );
    }

    /// A fresh install has no history at the first poll: the tracker is
    /// primed by that empty poll, so the first event ever banners.
    #[test]
    fn the_first_event_after_an_empty_first_poll_banners() {
        let config = Config::default();
        let mut tracker = BannerTracker::new();
        assert!(tracker.update(&[], &config).is_empty());
        let banners = tracker.update(
            &[completed(
                1,
                "org/repo",
                13,
                Verdict::ChangesRequested,
                1,
                0,
            )],
            &config,
        );
        assert_eq!(banners.len(), 1, "{banners:?}");
        assert_eq!(banners[0].key, "org/repo#13");
        // Once only.
        assert!(tracker
            .update(
                &[completed(
                    1,
                    "org/repo",
                    13,
                    Verdict::ChangesRequested,
                    1,
                    0
                )],
                &config
            )
            .is_empty());
    }

    /// A failed `GET /history` at the first poll does not prime the
    /// tracker: the first history that loads is still the silent backlog.
    /// A later failure raises nothing and keeps the watermark.
    #[test]
    fn a_failed_history_fetch_neither_primes_nor_replays() {
        let config = Config::default();
        let mut tracker = BannerTracker::new();
        assert!(tracker.update_loaded(None, &config).is_empty());
        let backlog = [completed(
            2,
            "org/repo",
            13,
            Verdict::ChangesRequested,
            1,
            0,
        )];
        assert!(
            tracker.update_loaded(Some(&backlog), &config).is_empty(),
            "the backlog after a failed first fetch is not news"
        );
        assert!(tracker.update_loaded(None, &config).is_empty());
        assert!(tracker.update_loaded(Some(&backlog), &config).is_empty());
        let news = [
            completed(5, "org/repo", 14, Verdict::ChangesRequested, 1, 0),
            backlog[0].clone(),
        ];
        assert_eq!(tracker.update_loaded(Some(&news), &config).len(), 1);
    }

    /// The ready event (`on_review_complete_approved`, which comment-only
    /// reviews share) is informational but plays its own `Glass`, so it is
    /// told apart from a blocked review by ear; a click opens the PR.
    #[test]
    fn ready_reviews_banner_with_the_glass_sound() {
        for verdict in [Verdict::Approved, Verdict::CommentOnly] {
            let banner = plan(
                &completed(1, "org/repo", 13, verdict, 0, 2),
                &Config::default(),
            )
            .expect("informational -> banner");
            assert_eq!(banner.sound.as_deref(), Some("Glass"));
            assert_eq!(
                banner.url.as_deref(),
                Some("https://github.com/org/repo/pull/13")
            );
        }
    }

    /// `notifications.sounds` picks the sound per event and per repo, the
    /// same resolution the daemon uses; `none` keeps the banner silent.
    #[test]
    fn event_sounds_pick_the_banner_sound_per_repo() {
        use prx::config::{EventSounds, PartialNotifications, PartialOverrides, RepoConfig};
        let mut config = Config::default();
        config
            .defaults
            .notifications
            .sounds
            .on_review_complete_blocking = Some("Sosumi".into());
        config.repos.push(RepoConfig {
            name: "acme/quiet".into(),
            overrides: PartialOverrides {
                notifications: Some(PartialNotifications {
                    sounds: Some(EventSounds {
                        on_review_complete_approved: Some("none".into()),
                        ..EventSounds::default()
                    }),
                    ..PartialNotifications::default()
                }),
                ..PartialOverrides::default()
            },
        });
        let blocked = |repo: &str| {
            plan(
                &completed(1, repo, 1, Verdict::ChangesRequested, 1, 0),
                &config,
            )
            .unwrap()
            .sound
        };
        let ready = |repo: &str| {
            plan(&completed(1, repo, 1, Verdict::Approved, 0, 0), &config)
                .unwrap()
                .sound
        };
        assert_eq!(blocked("org/repo").as_deref(), Some("Sosumi"));
        assert_eq!(blocked("acme/quiet").as_deref(), Some("Sosumi"));
        assert_eq!(ready("org/repo").as_deref(), Some("Glass"));
        assert_eq!(ready("acme/quiet"), None);
    }

    /// A new PR has a history entry now, so the app raises its banner
    /// (while the app runs, the daemon leaves banners to it); an event this
    /// build does not know raises nothing.
    #[test]
    fn new_pr_entries_banner_and_unknown_entries_do_not() {
        let entry = HistoryEntry::NewPr {
            ts: ts(1),
            repo: "org/repo".into(),
            number: 21,
            title: "Add rate limits".into(),
            author: "a".into(),
        };
        let banner = plan(&entry, &Config::default()).expect("on_new_pr is informational");
        assert_eq!(banner.key, "org/repo#21");
        assert_eq!(banner.body, "New PR: Add rate limits");
        assert_eq!(banner.sound, None);
        assert_eq!(
            banner.url.as_deref(),
            Some("https://github.com/org/repo/pull/21")
        );
        assert!(plan(&HistoryEntry::Unknown, &Config::default()).is_none());
    }

    #[test]
    fn silent_events_never_banner() {
        let config = Config::default();
        for entry in [
            merged(1, "org/repo", 13),
            closed(1, "org/repo", 13),
            skipped(1, "org/repo", 13),
        ] {
            assert!(
                plan(&entry, &config).is_none(),
                "{entry:?} is silent-tier by default and must not banner"
            );
        }
    }

    #[test]
    fn tier_table_overrides_are_honored() {
        // The user silenced informational banners: no banner, even for
        // completed reviews.
        let mut config = Config::default();
        config.notification_tiers.informational.banner = false;
        assert!(plan(
            &completed(1, "org/repo", 13, Verdict::CommentOnly, 0, 1),
            &config
        )
        .is_none());

        // The user re-tiered merges to urgent: a merge banners with sound.
        let mut config = Config::default();
        config.defaults.notifications.on_merged = Tier::Urgent;
        let banner = plan(&merged(1, "org/repo", 13), &config).expect("re-tiered merge banners");
        assert_eq!(banner.sound.as_deref(), Some("Basso"));
        assert_eq!(banner.body, "Merged");
    }

    #[test]
    fn org_and_repo_notification_overrides_pick_the_tier_per_repo() {
        use prx::config::{OrgConfig, PartialNotifications, PartialOverrides, RepoConfig};
        let mut config = Config::default();
        // Org `acme` re-tiers merges to urgent; repo `acme/quiet` pulls them
        // back to informational; `org/repo` keeps the silent default.
        config.orgs.push(OrgConfig {
            org: "acme".into(),
            overrides: PartialOverrides {
                notifications: Some(PartialNotifications {
                    on_merged: Some(Tier::Urgent),
                    ..PartialNotifications::default()
                }),
                ..PartialOverrides::default()
            },
        });
        config.repos.push(RepoConfig {
            name: "acme/quiet".into(),
            overrides: PartialOverrides {
                notifications: Some(PartialNotifications {
                    on_merged: Some(Tier::Informational),
                    ..PartialNotifications::default()
                }),
                ..PartialOverrides::default()
            },
        });
        let urgent = plan(&merged(1, "acme/web", 1), &config).expect("org override banners");
        assert_eq!(urgent.sound.as_deref(), Some("Basso"));
        let info = plan(&merged(1, "acme/quiet", 2), &config).expect("repo override banners");
        assert_eq!(info.sound, None);
        assert!(plan(&merged(1, "org/repo", 3), &config).is_none());
    }

    #[test]
    fn new_commits_resolve_the_on_new_commits_tier() {
        // Default: informational -> banners without a sound.
        let banner = plan(&new_commits(1, "org/repo", 13), &Config::default())
            .expect("on_new_commits defaults to informational -> banner");
        assert_eq!(banner.key, "org/repo#13");
        assert_eq!(banner.sound, None, "informational tier has no sound");
        assert_eq!(banner.body, "New commits: re-review pending");
        assert_eq!(
            banner.url.as_deref(),
            Some("https://github.com/org/repo/pull/13")
        );

        // Re-tiered to urgent: banners with the urgent sound.
        let mut config = Config::default();
        config.defaults.notifications.on_new_commits = Tier::Urgent;
        let banner =
            plan(&new_commits(1, "org/repo", 13), &config).expect("re-tiered new commits banner");
        assert_eq!(banner.sound.as_deref(), Some("Basso"));

        // Re-tiered to silent (banner: false): no banner at all.
        let mut config = Config::default();
        config.defaults.notifications.on_new_commits = Tier::Silent;
        assert!(plan(&new_commits(1, "org/repo", 13), &config).is_none());
    }

    fn started(n: u64, repo: &str, number: u64) -> HistoryEntry {
        HistoryEntry::ReviewStarted {
            ts: ts(n),
            repo: repo.to_string(),
            number,
            title: "t".to_string(),
            author: "a".to_string(),
            agent: None,
        }
    }

    /// 8.4: with `on_review_started` at a banner tier, a review start that
    /// arrives via history polling raises a client banner (the default
    /// `informational` tier banners without sound; urgent adds its sound).
    #[test]
    fn review_started_banners_at_its_configured_tier() {
        let mut tracker = BannerTracker::new();
        let config = Config::default();
        assert!(tracker
            .update(&[merged(1, "org/repo", 9)], &config)
            .is_empty());
        let banners = tracker.update(
            &[started(2, "org/repo", 13), merged(1, "org/repo", 9)],
            &config,
        );
        assert_eq!(banners.len(), 1, "{banners:?}");
        assert_eq!(banners[0].key, "org/repo#13");
        assert_eq!(banners[0].body, "Review started");
        assert_eq!(banners[0].sound, None);

        let mut urgent = Config::default();
        urgent.defaults.notifications.on_review_started = Tier::Urgent;
        let banner = plan(&started(3, "org/repo", 13), &urgent).expect("urgent banners");
        assert_eq!(banner.sound.as_deref(), Some("Basso"));

        let mut silent = Config::default();
        silent.defaults.notifications.on_review_started = Tier::Silent;
        assert!(plan(&started(3, "org/repo", 13), &silent).is_none());
    }

    /// 8.4: the master switch off → no client banner for ANY new event,
    /// urgent ones included; the watermark still advances (history is
    /// untouched, delivery only).
    #[test]
    fn master_switch_off_raises_no_banner_for_any_event() {
        let mut off = Config::default();
        off.defaults.notifications.enabled = false;
        off.defaults.notifications.on_merged = Tier::Urgent;
        let events = [
            started(2, "org/repo", 1),
            completed(3, "org/repo", 2, Verdict::ChangesRequested, 1, 0),
            completed(4, "org/repo", 3, Verdict::Approved, 0, 0),
            failed(5, "org/repo", 4),
            skipped(6, "org/repo", 5),
            merged(7, "org/repo", 6),
            closed(8, "org/repo", 7),
            new_commits(9, "org/repo", 8),
        ];
        for event in &events {
            assert!(plan(event, &off).is_none(), "{event:?}");
        }
        let mut tracker = BannerTracker::new();
        assert!(tracker.update(&[merged(1, "org/repo", 9)], &off).is_empty());
        let mut newest_first = events.to_vec();
        newest_first.reverse();
        assert!(tracker.update(&newest_first, &off).is_empty());
        // Switching back on later only banners events newer than the
        // watermark — nothing replays.
        assert!(tracker.update(&newest_first, &Config::default()).is_empty());
    }

    /// 8.4: the poller's config source picks up a saved master-switch change
    /// on the next poll (no shell restart).
    #[test]
    fn config_source_reloads_when_the_file_changes() {
        let dir =
            std::env::temp_dir().join(format!("prx-menubar-config-source-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yml");
        std::fs::write(&path, "defaults:\n  notifications:\n    enabled: true\n").unwrap();
        let mut source = ConfigSource::at(path.clone());
        assert!(source.current().defaults.notifications.enabled);
        std::fs::write(
            &path,
            "defaults:\n  notifications:\n    enabled: false   # silenced\n",
        )
        .unwrap();
        assert!(!source.current().defaults.notifications.enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An edit that keeps the file's length, written within the same second
    /// (same mtime on a coarse clock), is still picked up: the source
    /// compares content, not mtime and length.
    #[test]
    fn config_source_sees_a_same_length_edit() {
        let dir = std::env::temp_dir().join(format!(
            "prx-menubar-config-same-length-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yml");
        let sound = |name: &str| {
            format!("defaults:\n  notifications:\n    sounds:\n      on_new_pr: {name}\n")
        };
        std::fs::write(&path, sound("Glass")).unwrap();
        let mut source = ConfigSource::at(path.clone());
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, sound("Basso")).unwrap();
        // Pin the mtime back so only the content differs.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before)
            .unwrap();
        let sounds = source.current().defaults.notifications.sounds.clone();
        assert!(format!("{sounds:?}").contains("Basso"), "{sounds:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cold_start_marks_the_backlog_seen_without_bannering_it() {
        let mut tracker = BannerTracker::new();
        let backlog = vec![
            completed(3, "org/repo", 13, Verdict::ChangesRequested, 2, 0),
            completed(2, "org/repo", 13, Verdict::CommentOnly, 0, 1),
            merged(1, "org/repo", 9),
        ];
        assert!(
            tracker.update(&backlog, &Config::default()).is_empty(),
            "the cold-start backlog never banners"
        );
        // Re-reading the same history stays quiet as well.
        assert!(tracker.update(&backlog, &Config::default()).is_empty());
    }

    #[test]
    fn watermark_advances_and_only_newer_events_fire() {
        let config = Config::default();
        let mut tracker = BannerTracker::new();
        let old = completed(2, "org/repo", 13, Verdict::CommentOnly, 0, 1);
        assert!(tracker
            .update(std::slice::from_ref(&old), &config)
            .is_empty());

        // The next poll: the old entry again (unchanged) plus one new event.
        let fresh = completed(5, "org/repo", 14, Verdict::ChangesRequested, 1, 0);
        let banners = tracker.update(&[fresh.clone(), old], &config);
        assert_eq!(banners.len(), 1, "only the newer entry fires");
        assert_eq!(banners[0].key, "org/repo#14");
        // Feeding the identical payload again dedupes via the watermark.
        assert!(tracker.update(&[fresh], &config).is_empty());
    }

    #[test]
    fn new_silent_event_after_the_watermark_raises_nothing() {
        let config = Config::default();
        let mut tracker = BannerTracker::new();
        let backlog = completed(2, "org/repo", 13, Verdict::CommentOnly, 0, 1);
        assert!(tracker
            .update(std::slice::from_ref(&backlog), &config)
            .is_empty());
        // A merge lands after the shell is up: silent tier -> no banner.
        let banners = tracker.update(&[merged(6, "org/repo", 13)], &config);
        assert!(
            banners.is_empty(),
            "silent events must not banner: {banners:?}"
        );
    }

    #[test]
    fn an_empty_history_poll_does_not_reset_the_watermark() {
        let config = Config::default();
        let mut tracker = BannerTracker::new();
        let backlog = completed(2, "org/repo", 13, Verdict::CommentOnly, 0, 1);
        assert!(tracker
            .update(std::slice::from_ref(&backlog), &config)
            .is_empty());
        // History fetch failed (empty payload): nothing fires, and the next
        // real poll still distinguishes old from new.
        assert!(tracker.update(&[], &config).is_empty());
        let stale = completed(2, "org/repo", 13, Verdict::CommentOnly, 0, 1);
        assert!(tracker
            .update(std::slice::from_ref(&stale), &config)
            .is_empty());
    }

    #[test]
    fn same_pr_events_join_into_one_banner() {
        let config = Config::default();
        let mut tracker = BannerTracker::new();
        assert!(tracker
            .update(
                &[completed(1, "org/repo", 13, Verdict::CommentOnly, 0, 0)],
                &config
            )
            .is_empty());
        // Two new events for the same PR (newest first): one banner whose
        // body carries both summaries, sound from the newest event.
        let banners = tracker.update(
            &[
                completed(4, "org/repo", 13, Verdict::CommentOnly, 0, 3),
                completed(3, "org/repo", 13, Verdict::ChangesRequested, 1, 0),
            ],
            &config,
        );
        assert_eq!(banners.len(), 1, "{banners:?}");
        assert_eq!(banners[0].key, "org/repo#13");
        assert!(banners[0].body.contains(" · "), "{}", banners[0].body);
        assert!(
            banners[0].body.contains("Commented: 3 nits")
                && banners[0]
                    .body
                    .ends_with("Changes requested: 1 blocking issue"),
            "{}",
            banners[0].body
        );
        // Comment-only shares `on_review_complete_approved`, whose built-in
        // sound is Glass; the blocking event's Basso loses to the newer one.
        assert_eq!(
            banners[0].sound.as_deref(),
            Some("Glass"),
            "newest event's sound wins"
        );
    }

    #[test]
    fn a_burst_folds_into_at_most_three_banners() {
        let config = Config::default();
        let mut tracker = BannerTracker::new();
        assert!(tracker
            .update(
                &[completed(1, "org/repo", 1, Verdict::CommentOnly, 0, 0)],
                &config
            )
            .is_empty());
        // Five new blocking reviews on five distinct PRs, newest first
        // (`GET /history` order): 3 banners total, the last the aggregate.
        let burst: Vec<HistoryEntry> = (2..7u64)
            .rev()
            .map(|n| completed(n, "org/repo", n, Verdict::ChangesRequested, 1, 0))
            .collect();
        let banners = tracker.update(&burst, &config);
        assert_eq!(banners.len(), MAX_BANNERS_PER_TICK, "{banners:?}");
        assert_eq!(banners[0].key, "org/repo#6", "newest first");
        assert_eq!(banners[1].key, "org/repo#5");
        let aggregate = &banners[2];
        assert_eq!(aggregate.key, "");
        assert_eq!(aggregate.title, "PRX");
        assert!(
            aggregate.url.is_none(),
            "the aggregate has no single PR to open"
        );
        assert_eq!(aggregate.page.as_deref(), Some("history"));
        assert!(
            aggregate.body.starts_with("and 3 more events:"),
            "{}",
            aggregate.body
        );
    }

    /// The fallback notifier gets the text as arguments after a fixed
    /// script, never inside the script source.
    #[test]
    fn osascript_gets_the_text_as_arguments_not_as_script() {
        let hostile = r#"x" & (do shell script "id") & ""#;
        let banner = Banner {
            key: "org/repo#1".into(),
            title: "PRX — org/repo#1".into(),
            body: format!("Review failed: {hostile}"),
            sound: Some("Basso".into()),
            url: None,
            page: None,
        };
        let args = osascript_args(&banner);
        let split = args.iter().position(|arg| arg == "--").expect("a `--`");
        let (script, text) = args.split_at(split);
        assert!(
            script.iter().all(|part| !part.contains("do shell script")),
            "{script:?}"
        );
        assert_eq!(script[..2], ["-e", "on run argv"]);
        assert!(script[3].contains("sound name (item 3 of argv)"));
        assert_eq!(
            text[1..],
            [
                banner.title.clone(),
                banner.body.clone(),
                "Basso".to_string()
            ]
        );
        let silent = osascript_args(&Banner {
            sound: None,
            ..banner
        });
        assert!(!silent[3].contains("sound name"), "{silent:?}");
        assert_eq!(silent.len(), args.len() - 1);
    }

    #[test]
    fn aggregate_body_is_truncated() {
        assert_eq!(truncate_chars("abcdef", 6), "abcdef");
        assert_eq!(truncate_chars("abcdef", 5), "abcd\u{2026}");
        assert_eq!(truncate_chars("abcdef", 0), "abcdef");
    }

    #[test]
    fn click_through_honors_the_configured_browser() {
        let url = "https://github.com/o/r/pull/1";
        assert_eq!(click_through_args(url, &Browser::System), ["-open", url]);
        assert_eq!(
            click_through_args(url, &Browser::App("Firefox Nightly".into())),
            [
                "-execute".to_string(),
                format!("'open' '-a' 'Firefox Nightly' '{url}'")
            ]
        );
        assert_eq!(
            click_through_args(
                url,
                &Browser::Command(vec!["arc".into(), "--url={{URL}}".into()])
            ),
            ["-execute".to_string(), format!("'arc' '--url={url}'")]
        );
    }
}
