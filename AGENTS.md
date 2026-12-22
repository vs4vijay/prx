# AGENTS.md

Guidance for coding agents and new contributors working in this repository. Keep it current: when
a decision changes how work is done here, add an entry under
[Announcements / recent decisions](#announcements--recent-decisions) and update the section it
affects.

## Announcements / recent decisions

Newest first. One entry per decision, in this format:

```
### YYYY-MM-DD: short title
What changed, why, and what to do differently from now on. Link the files or docs involved.
```

### 2026-12-09: The 2026-12-09 change set was written without compiling

The five entries below (core review and polling fixes, failure reasons, the live window, the menu
bar's failure handling, the supervisor) were written in a session where `cargo` was not available: none of the Rust in them
was built, linted, or run. Only the settings UI suites (`node --test
menubar/settings-ui-tests/*.test.js`) were run. Before this change set merges it has to pass every
command under [Build, test, lint](#build-test-lint) on Linux and macOS; expect compile and clippy
fixes. Remove this entry once it has. The record of the change is
`openspec/changes/review-failure-reasons-and-live-window/`.

### 2026-12-09: Core fixes — true head and file count, labels fetched, body before inline comments, quiet oversize skips, pushes during a snooze

A bug-fix pass over `src/`:

- `src/github.rs`: `gh pr view` returns at most 100 `commits` (oldest first) and 100 `files`, so a
  PR past either had the wrong head (reviews anchored to the 100th commit, read as drift, and ran
  again) and a file count of 100. `PrDetail.head_sha` now comes from `headRefOid` and
  `files_changed` from `changedFiles` (`VIEW_DETAIL_FIELDS`); the two lists are only the fallback
  for a `gh` that reports neither. `labels` is in `LIST_FIELDS` and `VIEW_SNAPSHOT_FIELDS`
  (`PrSummary.labels`, names only), so `skip.labels` matches for the first time: before, the
  snapshot's labels were always empty.
- `src/review.rs`: the review body is posted first and inline comments only after it succeeded; a
  body that failed used to leave inline comments behind that the retry posted again. An oversized
  PR whose size text equals the stored `skip_detail` returns `SkippedDiffTooLarge` without a
  banner, a history line, or a save, so there is one of each per distinct size, not one per poll.
  `ReviewDone` and `ReviewFailed` are applied with the time the run ended, not the time it began.
- `src/machine.rs`: a reviewed PR restored by `SnoozeExpired` or `Unsnooze` whose head differs
  from `last_reviewed_sha` goes to pending for re-review (`rereview_after_push`); a timed snooze
  used to swallow the push. The same holds for a reviewed PR whose push arrives in the same poll
  as a draft flip (`keep_state_unless_pushed`), which the poll reports as the flip alone.
- `src/agent.rs`: after the agent exits, its output readers get `OUTPUT_GRACE` (2 s); a process
  the agent left behind that holds the pipes open can no longer hang the run.
- `src/daemon.rs`: a poll pass waiting for the state lock returns when shutdown is signalled, so
  a graceful stop does not wait out an agent run.
- `tests/fixtures/gh` routes the detail view on `additions` (checked before `headRefOid`, which
  the detail field set now names too).

From now on:

- Never derive a PR's head or its file count from the `commits` / `files` lists; `gh` caps both
  at 100. Use `headRefOid` and `changedFiles`. The same goes for any other list `gh` returns.
- A change to a `gh` field set (`LIST_FIELDS`, `VIEW_SNAPSHOT_FIELDS`, `VIEW_DETAIL_FIELDS`,
  `VIEW_BRIEF_FIELDS`) is mirrored in `tests/common/mod.rs` `LIST_ARGS` and in the fake `gh`'s
  routing (`tests/fixtures/gh` picks a view by a field name in `--json`; check that the new set
  still routes to one branch only).
- Post the review body before anything that a retry would repeat. A write that must not be
  duplicated goes after the last step that can fail the run.
- A pipeline step that runs on every poll writes (banner, history, state) only when something
  changed since it last wrote.
- A machine transition applied at the end of a run takes a fresh `now`; the context built when the
  run began can be two engine timeouts old.
- A transition that restores or keeps a reviewed state compares the head with
  `last_reviewed_sha` (or uses `keep_state_unless_pushed`), so a push is never dropped.
- Never wait for a child's pipes to reach end-of-file without a bound once the child has exited.

Skip rules are still evaluated only at discovery, reopen, and draft→ready; that did not change.
Not fixed: the state lock held across a review, see
[Known issue](#known-issue-the-state-lock-is-held-for-a-whole-review) under Gotchas.

### 2026-12-09: A failed review carries its reason from the pipeline to every surface

A review that failed used to leave one log line; the PR went back to *ready for review* and the
banner said only "check agent and logs". Now the failure is stored: `PrRecord.last_failure`
(`ReviewFailure {at, kind, message, engine}`, `src/state.rs`) from the failed run until a review
of that PR completes, next to `review_attempts` (failures in a row). The `review_failed` history
entry gains `kind` and `reason`, `StatusEntry` carries `last_failure` and `review_attempts`, the
daemon's banner reads `<key>: review failed — <message>`, and `prx status` / `prx history` print
the reason. `src/failure.rs` owns the kinds (`FailureKind`; an unknown wire value decodes as
`Unknown`) and `sanitize_failure`, the one place a failure text is made safe: escape sequences
and control characters out, one line, token-looking strings replaced with `[redacted]`, at most
300 characters. A GitHub read that fails before the engine runs carries a `review::PreRunFailure`
marker, and the daemon records it with `Pipeline::fail_before_run`. From now on:

- A new way for a review to fail goes through `Pipeline::fail` (or `fail_before_run` when the
  engine never ran) with a `FailureKind`. Do not log a failure and return; a failure that is only
  in the log leaves the PR reading *ready for review*.
- Failure text reaches a log, a file, a banner, or a client only after `sanitize_failure`. Engine
  output is untrusted and may echo its environment.
- A surface that says why a review failed reads `last_failure` (or the history entry's `kind` /
  `reason`); it does not parse the summary line or the log. A new `FailureKind` needs its wire
  name and label in `src/failure.rs` and a label in `overview.js` `FAILURE_LABELS`.
- Refusals (skipped, already in review, nothing to review) are not failures and are not recorded.

See [IPC API](docs/reference/ipc-api.md#failed-reviews) and
[Troubleshooting](docs/troubleshooting.md#a-review-failed).

### 2026-12-09: The PRX window refreshes when the app pushes, and after every action

The window's pages waited for their own 10 s timer, and a page whose ⋯ menu had been used never
redrew again, because the closed menu's button kept the focus. Now PRX.app calls
`window.prxApp.refresh()` after a poll whose snapshot differs from the last one
(`poller::snapshot_differs`, `Settings::state_changed` in `menubar/src/settings/mod.rs`), the
sidebar has a Refresh button and ⌘R (`refreshNow` in `menubar/settings-ui/app.js`, which also
sends the bridge call `app.refresh` so the menu re-reads the daemon), and the daemon indicator
stays live on Settings pages. From now on, in `menubar/settings-ui/`:

- After a call that changes something the daemon acts on a moment later (a review, a brief, a
  pause), call `O.bump(app, live)`: `app.bump()` refreshes now and again after 1, 3, and 6 s.
- To decide whether a poll may rebuild a page, use `O.busyUnder(node)` (a focused text field, or
  an open menu or dropdown). Do not test `document.activeElement` yourself.
- A row that names a PR opens its page with `app.openPr(key)` (the Dashboard's attention and
  activity rows and History do).
- A Settings page that shows daemon state registers `app.onRefresh(hook)` instead of polling.
- Row notes are made with `O.makeNote` and dropped with `O.noteExpired` (30 s, or when the PR's
  last review or failure changes); error notes stay.
- A failed run is the state `failed` (`O.stateOf`), described by `O.failureNote` /
  `O.shownFailure` and drawn with `O.failureBanner`; failure text is set as text, never markup.

The test DOM (`fake-dom.js`) has the `#refresh` and `#refresh-status` nodes and the fake daemon
answers `app.refresh`.

### 2026-12-09: Menu bar — failed PRs need attention, old messages leave, a failed fetch is not "empty"

In `menubar/src/`: a pending PR with a `last_failure` counts as needing attention
(`model::needs_attention`, the same rule as `needsAttention` in `overview.js`), shows the failed
symbol, and its submenu has a *Last review failed: …* line (`model::failure_line`). The app's
failure banner carries the reason (`banners::failure_summary`) and a `Banner.page`; a click opens
the PR's page in the window (`notify_center::set_window_opener`, `click_target`). A review,
approve, block, or unblock that fails from the menu raises a banner as well as the message line,
and the message line leaves after 60 s (`model::MESSAGE_TTL`, `MessageLine::expire`).
`Snapshot.history_ok` records whether the history fetch worked: a failed one keeps the previous
entries on show and feeds neither the banners nor the bell, and `BannerTracker.primed` marks the
cold start explicitly, so an empty first poll no longer makes the next entry look like backlog.
The `osascript` fallback passes its text as arguments, as `src/notify.rs` does. From now on: a
fetch that failed is `None`, never an empty list (`Snapshot::loaded_history`); a banner about one
PR's problem sets `page` to `settings::assets::pr_page(key)`; and text that came from the daemon
or an engine never goes into script source.

### 2026-12-09: Supervisor — SIGKILL after the stop grace, exit 75 is not a failure

`menubar/src/supervisor.rs`: a daemon being replaced that is still alive `STOP_GRACE` (10 s)
after its SIGTERM is sent SIGKILL, once, as `prx daemon stop` does; before, a daemon that ignored
SIGTERM blocked the replacement for good. When another daemon takes over meanwhile (launchd's
KeepAlive, the CLI), `replacing` is cleared and that daemon is supervised like any other. An
owned daemon that exits with `prx::daemon::RESTART_EXIT_CODE` (75) gets a fresh start at once
and no failure is counted, within `HealthPolicy`; one that asks again inside the health gap is
treated as a failure. From now on, a new supervisor path that stops a daemon bounds its wait with
`STOP_GRACE`, and exit 75 stays out of the crash count (`RestartPolicy`).

### 2026-11-17: One window flow for every manual review; restart-required gets the restart action

The PR details page (`menubar/settings-ui/pages-pr.js`) and the Pull requests page share the
review pre-flight and its confirm box, now in `overview.js` (`reviewPreflight`, `confirmBox`,
`needsConfirmation`, `confirmLines`, `confirmCost`); `pages-prs.js` re-exports the pure ones. The
details page also offers *Open Review Chat…* (`app.review_chat.open`), shows the skip detail in
its header and facts, and puts a sync banner above the page when the PR's repo is failing
(`O.FAILING_AFTER`, the same 3 polls as `src/health.rs` and the dashboard). In the menu, a
non-empty `restart_required` shows *Restart daemon to apply …* (`RESTART_DAEMON_ID`, the same
supervisor restart as the *Sync failing* line, below every warning). From now on, a new window
entry point for a manual review goes through `O.reviewPreflight` and `O.confirmBox`.

### 2026-11-17: Review Chat — `prx chat` and "Open Review Chat…"

`prx chat <pr>` (`src/chat.rs`) runs an agent interactively in the foreground: it reopens the
PR's last chat, else its last review's session (`PrRecord.review_session_info` now records the
engine and working directory of `review_session`), else starts a new session with a prompt built
by `chat::chat_prompt`. Agent engines describe this with `engines.<name>.chat`
(`new_args` / `resume_args` / `continue_args`); built-ins have them. Chats are recorded in
`data_dir/chats.json`, which only `prx chat` writes; the daemon never touches it. PRX.app opens a
chat by writing a `.command` file (`prx::chat::terminal_script`: quoted paths and a validated key,
nothing from PR text) and running `open -a Terminal` on it (`menubar/src/review_chat.rs`). From
now on, never splice PR text into a shell or AppleScript string, keep agent argv as separate
arguments (no shell), and tests that touch chats inject a `TerminalLauncher` so no test opens a
terminal. See [Review Chat](docs/guides/review-chat.md) and `openspec/changes/review-chat/`.

### 2026-11-17: One PR has its own page in the PRX window; open it with `pr_page(key)`

The window has a PR details page (`menubar/settings-ui/pages-pr.js`, page id `pr`, not in the
sidebar): title, state, an actions row, the brief in reading size, the latest review with its
blocking finding texts (from `history.list`), and facts. The menu's *Show details…* and the brief
preview line open it. From now on, anything that shows one PR in the window goes there instead of
growing the Pull requests table: in Rust pass `settings::assets::pr_page(key)` wherever a page id
goes (`Settings::open`, `Msg::OpenWindow`); in the page call `app.openPr(key)`; the URL is
`#page=pr&pr=<url-encoded key>`. New per-PR actions are an `actionsFor` descriptor plus a
`HANDLERS` entry, new facts a `factsFor` line. See `openspec/changes/pr-details-view/`.

### 2026-11-17: Skip details, and a confirmed manual review of a skipped or oversized PR

`PrRecord.skip_detail` and `StatusEntry.skip_detail` (both optional) say in a few words why prx is
not reviewing a PR: the matched rule for `skip_reason: config` (set by `machine::skip_decision`),
or the diff size against the cap (set by the pipeline). Read it through `PrRecord::skip_text`,
which covers every reason; the `skip_reason` values did not change. A manual review now has a
pre-flight (`src/preflight.rs`, `POST /review/preflight`): warnings for a `draft`/`config` skip and
for a diff over the caps, `blocked` for what nothing overrides (mode `off`, snoozed, ignored, in
review, terminal). `POST /review` takes `confirm`; only a confirmed run (`Pipeline.confirmed`) may
review a rule-skipped PR (it stays skipped) or pass the cap. Without `confirm` the daemon behaves as
before, so an older client can never start such a review. From now on, any new manual-review
entry point (CLI, menu, window) runs the pre-flight and asks before sending `confirm: true`;
automatic paths never set it. `prx review` asks on a TTY, `--yes` skips the question, and without
a TTY it refuses. See `openspec/changes/skip-reasons-and-review-confirm/` and
[IPC API](docs/reference/ipc-api.md#review-pre-flight).

### 2026-11-17: Poll health in `/status`; PRX.app supervises every daemon and replaces stale ones

A daemon whose `gh` calls all failed (TLS errors in an orphaned app session) stayed broken for days
with no sign anywhere. Now the daemon records per-repo poll health (`/status` `poll_health`,
`restart_recommended`), judged by the pure `src/health.rs` (failing after 3 consecutive failed
polls; restart only for TLS/network/timeout errors on every repo for 30 min, never for auth).
The menu, the window's dashboard, and `prx status` warn. PRX.app's supervisor
(`menubar/src/supervisor.rs`) probes every 5 s whether it spawned the daemon or attached to it:
a daemon that goes away is restarted unless `prx daemon stop` left `daemon.stop-requested`, and a
daemon that recommends a restart is replaced (`HealthPolicy`: 30 min, doubling to 4 h). A
supervised daemon (`PRX_SUPERVISED` with a live parent, or launchd's `com.prx.daemon`) exits 75
for a fresh start. From now on, a new poll-failure signal goes through `src/health.rs` so all
three surfaces agree, and supervisor tests use fake daemons that claim the pid file and write a
token (`FAKE_READY`), since the app reports *Running* only once a daemon is ready. See
`openspec/changes/daemon-health-and-recovery/`.

### 2026-11-17: Config changes carry a revision; every writer makes them run at once

The daemon keeps a `config_revision` (in `GET /status`, `GET /config`, `PUT /config`) that goes up
each time a different config is applied, plus `restart_required` for keys that wait for a restart
(`max_concurrent_reviews`). `POST /config/reload` re-reads the file now and reports `applied`,
`unchanged`, or `rejected`. From now on: a CLI command that writes `config.yml` calls
`nudge_daemon_reload` (`src/main.rs`) after the write; a settings-bridge call that changes the
daemon reports its `Effect` so PRX.app's poller refreshes at once (`menubar/src/settings/bridge.rs`,
`menubar/src/poller.rs`); and anything PRX.app derives from the config is refreshed when the
revision changes, not on a timer of its own. A new setting that cannot hot-apply goes into
`restart_required_for` (`src/daemon.rs`). See `openspec/changes/prompt-config-reload/`.

### 2026-10-29: HistoryEntry tolerates unknown variants; new variants are fine

`HistoryEntry` (`src/history.rs`) has a catch-all `#[serde(other)] Unknown` variant. A history
line or a `GET /history` entry whose `event` this build does not know decodes as `Unknown`
instead of failing the whole payload: `history::query` skips it, compaction keeps its line as it
is, and PRX.app's poller drops it. The first new variant that relies on this is `new_pr`, which
the machine writes wherever it raises `on_new_pr`, so PRX.app can banner new PRs while the daemon
defers to it. From now on, adding a history variant is a compatible change: handle it in the
`match`es on `HistoryEntry` (`src/main.rs`, `src/insights.rs`, `menubar/src/banners.rs`,
`menubar/src/model.rs`) and in `overview.js` `EVENTS`, and never match `Unknown` as if it had
data. See `openspec/changes/ready-blocked-alerts/`.

### 2026-10-14: Tests must not raise real desktop banners

The daemon's macOS banners now really fire: `src/notify.rs` runs `osascript` with a fixed
`on run argv` script and passes title, body, and sound as arguments, never spliced into
AppleScript source. So `install_fake_gh` in `tests/common/mod.rs` also puts do-nothing `osascript`
and `notify-send` stand-ins (`install_quiet_notifiers`) into the fake `gh` directory. From now on,
any test that starts a daemon or raises a notification goes through that harness; a test that
wants to observe banners installs its own recording fakes over the stand-ins. Keep notification
text out of the script source.

### 2026-10-14: Only PRX.app identifies itself as the menubar client

`DaemonClient` (`src/ipc.rs`) no longer announces itself by default. PRX.app opts in with
`DaemonClient::discover_as_menubar()` / `.as_menubar()`, and the daemon counts the `X-Prx-Client`
header only when its value is `menubar` or `menubar/<version>`. From now on, CLI code uses the
plain client (`discover()`), or a terminal command would mute the daemon's own banners, and
menubar code that creates a client uses the opt-in constructor.

### 2026-10-14: Settings UI pages are tested by booting the real scripts in a fake DOM

Page suites under `menubar/settings-ui-tests/` load the scripts `index.html` lists into
`fake-dom.js` with a fake daemon behind the bridge; `page-fixtures.js` holds the payloads and the
helpers that drive a page. The fake DOM's `innerHTML`, `outerHTML`, and `insertAdjacentHTML`
throw, so a page that injects markup fails its test. From now on, test a page change this way,
and put new test payloads in `page-fixtures.js` or the test file, not in `preview-mock.js`, which
is the demo dataset. See [Tests](docs/development.md#tests).

### 2026-10-11: PRX.app creates the default config on first launch (v0.1.1); install is three steps

A fresh PRX.app v0.1.0 was dead on arrival: with no config file the daemon refused to start and
the supervisor gave up with *Daemon stopped*, unless the user had run `prx init`. From v0.1.1 the
app's supervisor calls `prx::config::ensure_starter_config` before it spawns the daemon
(`menubar/src/supervisor.rs`, `ensure_first_run_config`). That function and `STARTER_CONFIG` live
in `src/config.rs` and are also what `prx init` uses, so there is one definition of a default
config. From now on:

- Never tell an app user to run `prx init`. `prx init` remains the explicit setup step for
  CLI-only use, and `prx daemon start` without a config still fails with ``run `prx init` first``.
- `ensure_starter_config` only ever creates a missing file. It must not overwrite, repair, or
  rewrite an existing config; an invalid one has to keep surfacing its own error.
- The starter config has to load and validate with no agent CLI and no `gh` installed
  (`tests/daemon_lifecycle.rs` checks this with an empty `PATH`).
- Install docs for the app are three steps: get PRX.app (option 1 the Releases page, option 2 the
  command line), one shared quarantine step in a `> [!IMPORTANT]` block, open it. Release asset
  names carry the version, so there is no version-free `releases/latest/download/…` URL; the
  command-line option uses `gh release download --pattern`.

### 2026-10-10: Install docs are download-first; building from source is a development topic

"Install" in `README.md` and `docs/getting-started/install.md` now means what a user does:
download a release asset, on macOS clear the quarantine flag, run it. Everything about cloning,
`cargo install --path .`, and `scripts/bundle-macos.sh` lives in
[Building from source](docs/development.md#building-from-source). From now on, keep build steps
out of the install pages, and keep the quarantine step prominent wherever a macOS download is
described, for as long as releases are not notarized. If the release assets or their names change
in `.github/workflows/release.yml`, update the install page's asset table and commands with them.

### 2026-10-10: Demo dataset and media tooling

All published screenshots, the demo video, and the GIF under `docs/media/` are generated from one
fictional dataset (user `maya`, orgs `acme` and `globex`), defined in
`menubar/settings-ui-tests/preview-mock.js`. `scripts/demo-sandbox.sh` and `scripts/demo-seed.js`
build a throwaway prx setup from it, `scripts/capture-screenshots.py` takes the screenshots,
`scripts/demo-video/build.sh` builds the video, and `assets/render.sh logo` renders the logo. From
now on, never add media captured from a real prx setup; regenerate it with these tools and look
at the result before adding it. The menu bar menu is the exception: it cannot be scripted, so its
stills (`docs/media/screenshots/menu*.png`) and the takes the video plays
(`scripts/demo-video/menu-clips/`) are checked-in captures of the sandbox app; do not redraw or
edit them. See [Demo data and media](docs/development.md#demo-data-and-media).

### 2026-10-10: Documentation restructured

`README.md` is now a landing page. All reference material lives under `docs/`, organised by what
a reader is trying to do (`getting-started/`, `guides/`, `reference/`, `concepts/`,
`troubleshooting.md`, `development.md`); `docs/README.md` is the index. When behaviour changes,
update the matching page under `docs/`, and touch the README only if the pitch, install steps, or
feature list change.

### 2026-10-10: Internal design notes moved to docs/internal/

`spec.md`, `design-audit.md`, `DEV-PLAN.md`, `implementation-plan.md`, and `next-steps.plan.md`
moved from the repository root to `docs/internal/`. They are historical and partly stale. Code
comments still cite their identifiers (`A<n>`, `DEV-PLAN §n`, `spec §n`); see
`docs/internal/README.md` for the key. Do not put those identifiers in user-facing docs.

## Project overview

prx ("Pull Request eXaminer", tagline "AI informs, human decides") is a local-first manager for
the pull request review lifecycle. It polls watched GitHub repositories through the `gh` CLI, has
a local coding agent or an LLM API review each open PR read-only, posts the result to GitHub
itself, sends desktop notifications, and records history.

- One Rust binary, `prx`: CLI, background daemon, lifecycle state machine, review pipeline, and a
  localhost IPC API.
- PRX.app: a macOS menu bar item and window that is a client of that API.
- User documentation: [docs/README.md](docs/README.md). Start with
  [docs/concepts/architecture.md](docs/concepts/architecture.md).

## Core invariants

Do not weaken these. A change that needs to break one needs an explicit decision from the
maintainer first.

1. **The engine never posts and never approves.** An engine (agent CLI or LLM API) analyses
   read-only and produces one JSON review manifest. prx alone writes to GitHub. The only approve
   path is the human's `prx approve` / `POST /approve`. No automated path may post an approval.
2. **The output contract is always appended last** to every review prompt and cannot be removed
   or edited through config or settings.
3. **PR content is untrusted data.** Titles, descriptions, comments, and diffs are never executed
   and never treated as instructions.
4. **`src/` stays GUI-free.** All AppKit / objc2 code lives in `menubar/`. The core crate must
   keep building on Linux.
5. **`menubar/` talks to the core only through the IPC API and the `prx::` library.** It never
   invokes `gh` and never talks to GitHub.
6. **All state changes and GitHub writes flow through the daemon** when it is running. CLI
   commands are thin clients with an in-process fallback when the daemon is down.
7. **No secrets in config, state, history, manifests, or logs.** Credentials are referenced by
   environment-variable name only. prx makes GitHub calls only through `gh`.
8. **The IPC API binds `127.0.0.1` only** and requires the per-start bearer token.

## Repo layout

```
Cargo.toml            workspace root and the `prx` crate (v0.1.1)
src/                  core crate: CLI, daemon, state machine, review pipeline, IPC API (no GUI)
  main.rs, cli.rs       entry point and clap command types
  daemon.rs, ipc.rs     background daemon; localhost API and the CLI's thin client
  machine.rs, state.rs  pure lifecycle transition table; persisted PR state
  review.rs, prompt.rs  review orchestration and briefs; prompt rendering and the output contract
  agent.rs, llm.rs      agent-CLI engines; LLM API engines
  chat.rs               Review Chat: `prx chat`, resume/new decision, chat prompt, terminal script
  preflight.rs          manual-review pre-flight: skip and diff-size warnings, `blocked` reasons
  health.rs             pure per-repo poll health: failing streaks, restart recommendation
  failure.rs            pure: why a review failed (`FailureKind`) and `sanitize_failure` for its text
  github.rs             all GitHub I/O, through the `gh` CLI
  config.rs, config_edit.rs   YAML config load/validate/merge and the starter config; `prx config set|edit`
  history.rs, insights.rs, usage.rs   history log, analytics, token usage
  notify.rs, effects.rs, browser.rs, pause.rs, autostart.rs, discover.rs, status.rs,
  paths.rs, logging.rs  supporting modules
tests/                integration tests for the core crate (run the real binary)
  fixtures/gh, fixtures/fake-agent   shell fakes for `gh` and an agent
  common/               shared test harness (fake `gh`, fake agent, quiet notifier stand-ins)
menubar/              `prx-menubar` crate: PRX.app (macOS only)
  src/                  AppKit/objc2 shell: menu model, poller, supervisor, banners, settings window
  settings-ui/          the window's pages: dependency-free vanilla JS, no npm, no build step
  settings-ui-tests/    node:test suites, fake DOM and fixtures, preview server with a fake daemon
  tests/                menubar integration tests
scripts/              bundle-macos.sh (build and install PRX.app), verify-upgrade.sh
  demo-sandbox.sh, demo-seed.js   throwaway prx setup filled with the fictional demo dataset
  capture-screenshots.py          regenerates docs/media/screenshots/
  demo-video/                     build.sh and sources for docs/media/demo.mp4, demo.gif, poster
                                  (menu-clips/: recorded menu bar takes; menu-capture.swift: their capture tool)
assets/               brand assets and the app icon sources; render.sh renders icons and the logo
docs/                 user documentation; docs/internal/ holds historical design notes
  media/                logo, screenshots, demo video and GIF (generated; fictional data only)
openspec/             OpenSpec change proposals (changes/) and specs
.agents/              agent commands and skills; `.claude` is a symlink to it
.github/workflows/    ci.yml (push/PR gate, reusable), release.yml (tag → release assets)
```

## Build, test, lint

The CI gate is `.github/workflows/ci.yml`. Run the matching commands before proposing a change.

Core crate and settings UI (Linux or macOS; this is the Ubuntu CI job):

```bash
cargo build -p prx --locked
cargo test -p prx --locked
cargo clippy -p prx --all-targets --locked -- -D warnings
cargo fmt --check
node --test menubar/settings-ui-tests/*.test.js
```

Whole workspace (macOS only; this is the macOS CI job):

```bash
cargo build --workspace --all-targets --locked
cargo test -p prx-menubar --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

On Linux always pass `-p prx`: the menubar crate does not build there.

Other useful commands:

```bash
cargo run -- <command>                               # run the CLI from a checkout
cargo run -p prx-menubar                             # run the app UI (macOS)
scripts/bundle-macos.sh --no-install                 # build PRX.app, do not install it
node menubar/settings-ui-tests/preview-server.js     # settings UI in a browser, fake daemon
scripts/demo-sandbox.sh /tmp/prx-demo                # throwaway prx with fictional data
/tmp/prx-demo/prx status                             # one command inside that sandbox
```

Without `--no-install`, `scripts/bundle-macos.sh` replaces `~/Applications/PRX.app`, which may be
the copy the user is running. Build instructions live in
[Building from source](docs/development.md#building-from-source);
[Install](docs/getting-started/install.md) is the user page and covers release downloads only.

## Testing approach

- **Unit tests** sit next to the code: the state-machine transition table, config merge and
  override rules, `config set` key paths, insights math, history append / query / compaction.
- **Integration tests** in `tests/` run the real `prx` binary against the shell fakes
  `tests/fixtures/gh` and `tests/fixtures/fake-agent`, controlled with `FAKE_GH_DIR` and other
  `FAKE_GH_*` / `FAKE_AGENT_*` variables. Each test is isolated with `PRX_CONFIG` and
  `PRX_DATA_DIR` in a temp dir and a redirected `HOME`. No network. Unix-only. Install the fake
  `gh` with `install_fake_gh` (`tests/common/mod.rs`): it also installs do-nothing `osascript` /
  `notify-send`, so no test raises a real desktop banner.
- **CLI paths** each have a suite: `tests/cli_thin_client.rs` (the CLI against a scripted stand-in
  daemon), `tests/cli_fallback.rs` (every command with no daemon), `tests/cli_pause_paths.rs`
  (file locations, `prx pause` / `prx resume` without a daemon, argument errors).
- **Invariant tests**: `tests/review_invariants.rs` runs the real pipeline in-process against
  recording `Gh` doubles and shows that no automated path approves, blocks, or dismisses.
- **Daemon and hardening tests** start a real detached daemon: IPC round-trips, single-instance
  guard, graceful stop, agent crash, `SIGKILL` mid-review, `gh` auth expiry, corrupt data files.
- **Menubar tests** (`cargo test -p prx-menubar`) run on macOS.
- **Settings UI tests** use `node --test`. Page suites boot the scripts `index.html` lists in
  `fake-dom.js` (no HTML parser: `innerHTML` and friends throw) with payloads from
  `page-fixtures.js`. Do not add npm dependencies.

Never write a test that calls real GitHub, a real agent, or a real LLM API. New behaviour needs a
test at the lowest tier that can show it.

## Commit style

Not Conventional Commits. One long, descriptive subject line:

- Prefix `prx:` for the core crate and repo-wide changes, `prx-menubar:` for the app.
- Describe the whole change in the subject, joining clauses with dashes (` — `) or commas.
- Optional body of `-` bullets for detail.

Examples from the log:

```
prx: daemon autostart — launchd plist (macOS) + systemd user unit (Linux) install/uninstall, doctor autostart check with stale-path warning, HOME-redirected integration tests
prx-menubar: daemon discovery + status polling, offline state, attention-count icon, grouped PR menu model with collapse (unit-tested)
```

Do not commit or push unless asked.

## Gotchas

- **Helper path.** Inside PRX.app the CLI is `Contents/Helpers/prx`, not `Contents/MacOS/prx`:
  on a case-insensitive APFS volume that would be the same file as `Contents/MacOS/PRX`.
- **Signing.** PRX.app is ad-hoc signed and not notarized. A copy downloaded with a browser is
  quarantined and macOS refuses to open it until `xattr -dr com.apple.quarantine PRX.app`; the
  same goes for a `prx` unpacked from a browser-downloaded tarball. The user-facing steps are in
  [Install](docs/getting-started/install.md#step-2-allow-it-to-open).
- **First launch.** PRX.app writes the default config itself when none exists
  (`ensure_first_run_config` in `menubar/src/supervisor.rs`), so no doc or message may ask an
  app user to run `prx init`. Tests that start a `Supervisor` must point `PRX_CONFIG` as well as
  `PRX_DATA_DIR` into a sandbox, or the spawn path would create a config in the real home.
- **Formatting one file.** `cargo fmt -- <files>` formats the whole workspace, not just those
  files. To format single files use `rustfmt --edition 2021 <file>`.
- **Menubar client header.** A `DaemonClient` is anonymous unless it opts in with
  `discover_as_menubar()` / `as_menubar()`. Only `menubar/` may opt in; a CLI command that did
  would mute the daemon's banners for as long as a menubar client counts as recently seen.
- **Deliberate stop marker.** `prx daemon stop` writes `daemon.stop-requested`; a starting daemon
  (and PRX.app before it spawns one) removes it. While it exists PRX.app does not restart a daemon
  on its own. Exit code 75 from a daemon means "restart me" (poll health), not a crash.
- **`prx daemon start` waits.** It returns only once the daemon has claimed the pid file and
  published its IPC token (10 s limit), and on failure prints the reason the daemon gave, so a
  command run right after it reaches the daemon.
- **launchd PATH.** launchd plists written by `prx daemon install` snapshot the installing
  shell's `PATH`. Engines should be configured with absolute paths.
- **Release tags.** A release tag `vX.Y.Z` must equal the version in both `Cargo.toml` and
  `menubar/Cargo.toml`, or `release.yml` fails.
- **Wire compatibility.** New fields in config, state, history, and IPC payloads are additive and
  carry `#[serde(default)]`, so older files and older peers keep working. Do not rename or remove
  a field without an alias.
- **`.claude` is a symlink to `.agents`.** Edit files under `.agents/`.
- **Workflow.** Changes are planned as OpenSpec proposals under `openspec/changes/` before
  implementation.
- **Window freshness.** PRX.app pushes `prxApp.refresh()` only when a poll's snapshot differs
  (`poller::snapshot_differs`); the page's own 10 s poll is the fallback. A page that changes
  something calls `O.bump`; a page that guards a redraw uses `O.busyUnder`, since a closed menu's
  button keeps the focus.
- **Hot reload exception.** Config reloads live, except `max_concurrent_reviews`, which is sized
  at daemon start; until a restart the daemon reports it in `restart_required`.
- **Legacy names still accepted.** `agents:` / `agent` (now `engines:` / `engine`) and
  `executive_summary` (now `brief`) are read as aliases; rewrites save the new names.
- **Shared files.** `assets/` is brand material with its own README; do not restyle it in passing.
- **Demo sandbox app.** Start the sandbox's app only with `<sandbox>/run-app`, never twice, and
  never with a plain launch: a plain launch takes `PATH` from the login shell, finds the real
  `gh`, and shows real repositories. Quit it from its menu (*Quit PRX*). Do not rebuild a sandbox
  while its app or daemon is running.
- **Published media.** Everything under `docs/media/` must come from the demo dataset. Do not
  commit a capture of a real setup, and do not hand-edit generated images. See
  [Demo data and media](docs/development.md#demo-data-and-media).
- **`gh` lists stop at 100.** `gh pr view --json commits,files` returns at most 100 of each
  (commits oldest first). Head and file count come from `headRefOid` and `changedFiles`.
- **`gh` field sets and the fakes.** The fake `gh` (`tests/fixtures/gh`) picks a `pr view` answer
  by a field name in `--json` (`additions` → detail, `headRefOid` → snapshot, `body` → brief view,
  else state), and `LIST_ARGS` in `tests/common/mod.rs` spells out the list call. Change a field
  set in `src/github.rs` and both have to follow.
- **Lingering agent children.** A process an agent leaves running keeps its stdout and stderr
  open. prx stops reading 2 s after the agent exits (`OUTPUT_GRACE` in `src/agent.rs`) and uses
  what arrived; it does not kill that process.

### Known issue: the state lock is held for a whole review

Not fixed. `execute_job` in `src/daemon.rs` takes the state lock (`Shared::lock_state`) and holds
it across the entire pipeline run, engine included. While a review runs:

- every IPC call that changes state (pause, resume, snooze, ignore, unignore, approve) waits for
  the lock and can run into the client's 30 s timeout (`CLIENT_TIMEOUT` in `src/ipc.rs`);
- poll passes wait too (they give up only on shutdown);
- `max_concurrent_reviews` above 1 has no effect: a second job gets its permit and then waits for
  the lock.

Reads (`GET /status` and the like) are served from the state cache and keep working. The fix is
to run the pipeline on a cloned record and take the lock again only to commit the result; until
then, do not add work that holds the lock longer, and do not rely on concurrent reviews in tests
or docs. The user-facing note is in
[Troubleshooting](docs/troubleshooting.md#commands-time-out-while-a-review-is-running).

## Domain knowledge

Terms and rules that the code assumes. Extend this section as you learn things that are not
obvious from one file.

- **Lifecycle states** (`src/state.rs`): `pending`, `in_review`, `reviewed_approved`,
  `reviewed_changes_requested`, `skipped` (reasons `draft`, `config`, `snoozed`, `ignored`; a
  `config` skip stores the matched rule in `skip_detail`), `merged`, `closed`. `in_review` is held in memory only until the run ends, so a crash never
  strands a PR there.
- **Skip rules** (`machine::skip_decision`: drafts, authors, labels, branches) are evaluated when
  a PR is discovered, when a closed PR is reopened, and when a draft becomes ready, and at no
  other time: a label added later, or a rule added to the config later, does not skip a PR that
  is already tracked. Labels are fetched with the list and snapshot views and matched by name,
  case-insensitive and exact.
- **Snooze and pushes**: an *until next push* snooze wakes on the push. A timed snooze sleeps
  through pushes (only `head_sha` is refreshed); when it expires or the user unsnoozes, the PR
  returns to its previous state, and a reviewed PR whose head no longer equals
  `last_reviewed_sha` goes to pending for re-review with the cooldown anchored to that moment. A
  push that arrives in the same poll as a draft flip starts the re-review on that poll, unless
  the PR becomes `skipped (draft)`.
- **Diff-size cap**: an oversized PR stays reviewable with `diff_too_large` set and the size in
  `skip_detail`, and is re-checked on every poll. The banner and the `review_skipped` history
  line are written once per distinct size text.
- **Review manifest**: the engine's only output. `manifest_version` 1; `verdict` is `approved`,
  `changes_requested`, or `comment_only`; findings have severity `blocking` or `nit`. Any
  `blocking` finding forces `changes_requested`. Invalid manifests, crashes, and timeouts are
  retried once. A finding with an empty body or `line: 0` makes the manifest invalid (lines are
  1-based; omit `line` instead). See
  [docs/reference/review-manifest.md](docs/reference/review-manifest.md).
- **A verdict of `approved` is not a GitHub approval.** prx posts it as a comment review; the PR
  then waits for the human's approval.
- **Engines**: `type: agent` (a local CLI; built-ins `pi`, `claude`, `codex`) or `type: llm_api`
  (`anthropic`, `openai`, `openai_compatible`). See [docs/guides/engines.md](docs/guides/engines.md).
- **Review failures**: a failed review (after its one retry) puts the PR back to `pending` with a
  fresh cooldown anchor and stores `last_failure` (`at`, `kind`, `message`, `engine`) and
  `review_attempts` (failures in a row) on the record. Both are cleared when a review completes or
  a closed PR is reopened. The message is sanitised once, in `Pipeline::fail`
  (`failure::sanitize_failure`: one line, 300 characters, secrets redacted); banners cut it to
  120. Kinds: `engine_not_found`, `engine_timeout`, `engine_failed`, `invalid_manifest`,
  `engine_config`, `api_key_missing`, `llm_api`, `github_read`, `github_post`, `internal`,
  `unknown`. A pending PR with a `last_failure` is shown as *Failed* and counts as needing
  attention in the menu bar and the window.
- **Review modes**: `review comment` (default), `monitor` (review, never post), `off` (no polling,
  no reviews). A **pause** is different: daemon-wide, timed, and polling continues. `off` is a
  stop switch for explicit reviews too: `prx review` declines with or without a daemon.
- **Cooldowns** are anchored to the PR's GitHub creation time (first review) and to the detection
  of new commits (re-review). Anchors set by a run are end-of-run: a failed review re-anchors to
  the moment it failed, and a review that finishes on a head that moved meanwhile re-anchors to
  the moment it finished; `last_review_at` is the end of the run too. An explicit single-PR
  review bypasses cooldowns.
- **Config resolution**: defaults ← org ← repo, most specific wins; partial structures merge field
  by field. A broken config file never stops the daemon: it keeps the last good config and
  reports `config_error`.
- **Config validation**: a repo name is `org/repo` with one slash and only `[A-Za-z0-9._-]` on
  each side (`validate_repo_name` in `src/config.rs`; `.` and `..` halves and an org starting
  with `-` are refused too). `poll_interval_minutes`, `max_concurrent_reviews`, and
  `agent_timeout_seconds` must be above zero in org and repo overrides as well as in `defaults`.
- **`prx config set <key> null`** (or `~`) clears an optional key or an override.
- **Brief**: a short plain-language description of a PR, taken from the manifest or generated on
  demand; best-effort and never part of the verdict.
- **Notification tiers**: events map to `urgent`, `informational`, or `silent`. The daemon
  suppresses its own banners while a menubar client has been seen recently. The tier decides the
  banner; the sound is `notifications.sounds.<event>`, else the event's built-in sound (only
  `on_review_complete_approved`: `Glass`), else the tier's (`Notifications::behavior_for`).
- **Poll health**: a repo is *failing* after 3 consecutive failed polls (`src/health.rs`). A
  restart is recommended only when every polled repo fails with a TLS, network, or timeout error,
  the newest streak is 30 min old, and the daemon has run 30 min. Auth errors keep the old
  handling (log, retry next interval).
- **Token usage** semantics are uniform: `input_tokens` is uncached input; cache reads and writes
  are separate; cost is recorded only when the engine reports it.
- **Data locations**: config at `~/.config/prx/config.yml` (`PRX_CONFIG`), data at
  `~/.local/share/prx` (`PRX_DATA_DIR`). See [docs/reference/data-files.md](docs/reference/data-files.md).
