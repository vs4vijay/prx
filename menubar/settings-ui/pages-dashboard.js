// Dashboard (app-window spec): headline counts, the review mode and pause
// state, the PRs needing attention (each with its brief card, task 4.3),
// the latest history events, and the last 7 days' tokens and cost. Reads status.get, history.list and usage.get;
// refreshed by the app's poll while visible. `dashboardModel` is the pure
// view model (tested against preview-mock.js).
(function (root) {
  "use strict";
  const node = typeof module !== "undefined" && module.exports;
  const O = node ? require("./overview.js") : root.prxOverview;

  const ATTENTION_ROWS = 5;
  // Consecutive failed polls that make a repo "failing" (prx::health).
  const FAILING_AFTER = O.FAILING_AFTER;
  const RECENT_ROWS = 6;
  // A failed run's reason in a Recent activity row (the tooltip has it all).
  const REASON_CHARS = 60;
  function clip(text, max) { return text.length > max ? text.slice(0, max - 1).trimEnd() + "\u2026" : text; }
  // The bridge calls one refresh makes. History asks for more rows than it
  // shows: Recent activity keeps only the latest event per PR.
  const QUERIES = {
    status: {},
    history: { limit: RECENT_ROWS * 4 },
    usage: { bucket: "day", window: "7d", group: "none" },
  };

  // status: GET /status; history: GET /history ({entries}); usage: GET
  // /usage over 7 days, or null; usageError: the usage.get error (kind
  // `unsupported` = an older daemon); now: ms.
  function dashboardModel(status, history, usage, usageError, now) {
    const prs = (status && status.prs) || [];
    const open = prs.filter(function (pr) { return !O.isTerminal(pr); });
    // Changes requested, then failed review runs, then reviews in flight;
    // within each, the newest review.
    const attention = open.filter(O.needsAttention).sort(function (a, b) {
      const rank = function (pr) { return pr.state === "reviewed_changes_requested" ? 0 : O.stateOf(pr) === "failed" ? 1 : 2; };
      return rank(a) - rank(b) || (Date.parse(b.last_review_at || 0) || 0) - (Date.parse(a.last_review_at || 0) || 0) || O.compareKeys(a.key, b.key);
    });
    const paused = !!(status && status.paused_until && Date.parse(status.paused_until) > now);
    const overall = usage && usage.overall;
    return {
      counts: {
        tracked: open.length,
        attention: attention.length,
        ready: open.filter(O.readyForApproval).length,
        running: (status.in_flight || 0) + (status.queue_depth || 0),
        inFlight: status.in_flight || 0,
        queued: status.queue_depth || 0,
      },
      mode: { mode: status.review_mode || "review comment", label: O.modeLabel(status.review_mode), paused: paused,
        pausedUntil: paused ? status.paused_until : null, pause: O.pauseState(status, now) },
      attention: attention.slice(0, ATTENTION_ROWS).map(function (pr) {
        // A failed run says why in short ("Engine timed out"); the daemon's
        // message is the row's tooltip.
        const failed = O.stateOf(pr) === "failed" ? O.failureNote(pr, now) : null;
        return { key: pr.key, title: pr.title, state: O.stateLabel(pr), stateId: O.stateOf(pr), detail: failed ? failed.title : pr.summary || "",
          tip: failed ? failed.message : "", blocking: pr.state === "reviewed_changes_requested", pr: pr };
      }),
      attentionMore: Math.max(0, attention.length - ATTENTION_ROWS),
      // The latest event per PR (a "Review started" is dropped once the
      // same PR has a newer outcome).
      recent: latestPerPr((history && history.entries) || []).slice(0, RECENT_ROWS).map(function (e) {
        return { key: O.entryKey(e), title: e.title, when: O.ago(e.ts, now), ts: e.ts, text: O.eventSummary(e), event: e.event,
          stateId: entryState(e),
          // Why a review run failed, when the daemon recorded it.
          reason: e.event === "review_failed" ? O.entryFailure(e).reason : "" };
      }),
      configError: (status && status.config_error) || null,
      sync: syncWarning(status, now),
      week: overall ? {
        tokens: O.tokenTotal(overall),
        tokensText: O.formatTokens(O.tokenTotal(overall)),
        breakdown: O.usageBreakdown(overall),
        cost: overall.runs_with_cost ? O.formatCost(overall.cost_usd) : null,
        runs: overall.runs,
        withoutUsage: usage.runs_without_usage || 0,
      } : null,
      usageUnsupported: !!usageError && usageError.kind === "unsupported",
      // What a failed usage.get said (not for an older daemon without it).
      usageError: usageError && usageError.kind !== "unsupported" ? String(usageError.message || "The daemon did not answer.") : "",
    };
  }

  // GET /status poll_health -> the failing repos in one view (null when
  // every repo syncs): names, the streak's start, the longest streak and
  // its error, and whether the daemon recommends a restart.
  function syncWarning(status, now) {
    const health = (status && status.poll_health) || {};
    const failing = Object.keys(health).sort().filter(function (repo) {
      return (health[repo].consecutive_failures || 0) >= FAILING_AFTER;
    });
    if (!failing.length) return null;
    const worst = failing.reduce(function (a, b) {
      return (health[b].consecutive_failures || 0) > (health[a].consecutive_failures || 0) ? b : a;
    });
    const starts = failing.map(function (r) { return health[r].failing_since; }).filter(Boolean).sort();
    const polled = Object.keys(health).length;
    return {
      repos: failing,
      label: failing.length === 1 ? failing[0]
        : failing.length < polled ? failing[0] + " and " + (failing.length - 1) + " more"
          : "all " + failing.length + " repos",
      failures: health[worst].consecutive_failures,
      error: health[worst].last_error || "unknown error",
      since: starts.length ? O.ago(starts[0], now) : "",
      restart: !!status.restart_recommended,
    };
  }

  // Newest first in, newest first out; one entry per PR key.
  function latestPerPr(entries) {
    const seen = new Set();
    return entries.filter(function (e) {
      const key = O.entryKey(e);
      if (seen.has(key)) return false;
      seen.add(key);
      return true;
    });
  }

  // The state pill a history event shows (null: plain text only).
  function entryState(e) {
    if (e.event === "review_completed") return O.VERDICT_STATES[e.verdict] || null;
    if (e.event === "review_failed") return "failed";
    if (e.event === "review_started") return "in_review";
    if (e.event === "pr_merged") return "merged";
    if (e.event === "pr_closed") return "closed";
    if (e.event === "review_skipped") return "skipped";
    return null;
  }

  const api = { QUERIES: QUERIES, dashboardModel: dashboardModel, latestPerPr: latestPerPr, entryState: entryState, syncWarning: syncWarning, clip: clip };
  if (node) { module.exports = api; return; }

  // ---- window -------------------------------------------------------------

  const UI = root.prxForm;
  const bridge = root.prxBridge;
  const renderers = root.prxPageRenderers = root.prxPageRenderers || {};
  const el = UI.el;

  function stat(value, label, detail, onclick, tone) {
    return el("button", { type: "button", class: "stat" + (tone ? " " + tone : ""), onclick: onclick }, [
      el("span", { class: "stat-value", text: String(value) }),
      el("span", { class: "stat-label", text: label }),
      detail ? el("span", { class: "stat-detail", text: detail }) : null,
    ]);
  }

  function link(text, onclick) { return UI.button(text, onclick, "link small"); }

  // A list row that opens its PR's page (pages-pr.js) when the key is one
  // the window can open; a plain row otherwise (an odd key in history).
  function prRow(app, key, children, title) {
    const S = root.prxSchema;
    if (S && S.prKeyValid(key) && app.openPr) {
      return el("button", { type: "button", class: "list-row", title: title || null, onclick: function () { app.openPr(key); } }, children);
    }
    return el("div", { class: "list-row", title: title || null }, children);
  }

  // Open Pull requests with a state filter preset.
  function toPrs(app, state) {
    return function () {
      app.view("prs").preset = { state: state || "", repo: "", text: "" };
      app.go("prs");
    };
  }

  // Above the counts: the broken-config banner, then the review mode and
  // the pause side by side — the lasting posture and the temporary hold.
  function statusBanners(app, m, actions) {
    const nodes = [];
    if (m.configError) {
      nodes.push(UI.banner("error", "alert", "config.yml has an error.",
        "PRX keeps running the last good version until it is fixed: `" + (m.configError.message || "invalid configuration") + "`",
        [UI.button("Open config.yml", function () { app.go("raw"); })]));
    }
    if (m.sync) {
      nodes.push(UI.banner("error", "alert", "PRX can't sync with GitHub.",
        "Polls for " + m.sync.label + " have failed " + m.sync.failures + " times in a row" +
        (m.sync.since ? " (since " + m.sync.since + ")" : "") + ", so this page may be out of date: `" + m.sync.error + "`. " +
        (m.sync.restart
          ? "A fresh daemon should fix this, and PRX restarts it on its own. To restart it now, choose the Sync failing line in the PRX menu."
          : "To restart the daemon, choose the Sync failing line in the PRX menu.")));
    }
    const S = root.prxSchema;
    const option = (S && S.MODE_OPTIONS || []).find(function (o) { return o.value === m.mode.mode; }) || { icon: "review", detail: "" };
    nodes.push(el("div", { class: "posture" }, [
      el("div", { class: "posture-mode" + (m.mode.mode === "off" ? " off" : ""), "data-mode": m.mode.mode }, [
        el("span", { class: "mode-glyph", "aria-hidden": "true" }, [UI.icon(option.icon)]),
        el("div", { class: "pause-text" }, [
          el("p", { class: "posture-label", text: "Review mode" }),
          el("p", { class: "pause-title", text: m.mode.label }),
          el("p", { class: "help", text: option.detail }),
        ]),
        UI.button("Change", function () { app.go("general"); }, "small"),
      ]),
      O.pausePanel(UI, m.mode.pause, actions.pause, "Pause"),
    ]));
    return nodes;
  }

  function build(app, m, briefs, actions) {
    const nodes = statusBanners(app, m, actions);
    // First run: nothing watched yet. Say how to start instead of zeros.
    if (!m.counts.tracked && O.watchesRepos(app.loaded() || actions.config) === false) {
      nodes.push(el("div", { class: "panel onboarding" }, [UI.empty("repo", "Watch your first repo",
        "PRX reviews the open PRs of the repos and orgs you watch. Add one on Repos & Orgs, and its PRs show up here after the next check of GitHub.",
        [UI.button("Add a repo", function () { app.go("repos"); }, "primary")])]));
      return nodes;
    }
    nodes.push(el("div", { class: "stats" }, [
      stat(m.counts.tracked, "Tracked PRs", null, toPrs(app, "")),
      stat(m.counts.attention, "Need attention", null, toPrs(app, "attention"), m.counts.attention ? "alert" : null),
      stat(m.counts.ready, "Ready for approval", null, toPrs(app, "ready"), m.counts.ready ? "good" : null),
      stat(m.counts.running, "Running or queued", m.counts.inFlight + " running · " + m.counts.queued + " queued", toPrs(app, "in_review")),
    ]));
    const attention = m.attention.length ? m.attention.map(function (a) {
      return el("div", { class: "attention-item" }, [
        prRow(app, a.key, [
          O.pill(UI, a.stateId, a.state),
          el("span", { class: "list-main" }, [el("span", { class: "list-key", text: a.key }), el("span", { class: "list-title", text: a.title })]),
          el("span", { class: "list-aside", text: a.detail }),
        ], a.tip),
        briefs.card(a.pr),
      ]);
    }) : [el("p", { class: "list-empty", text: "Nothing needs you right now." })];
    if (m.attentionMore) attention.push(el("p", { class: "list-empty", text: "+" + m.attentionMore + " more" }));
    nodes.push(el("section", {}, [
      el("div", { class: "section-head" }, [el("h2", { text: "Needs attention" }), link("All pull requests", toPrs(app, ""))]),
      el("div", { class: "panel list" }, attention),
    ]));
    const recent = m.recent.length ? m.recent.map(function (r) {
      return prRow(app, r.key, [
        el("time", { class: "list-when", datetime: r.ts, text: r.when }),
        el("span", { class: "list-main" }, [el("span", { class: "list-key", text: r.key }), el("span", { class: "list-title", text: r.title })]),
        el("span", { class: "list-aside" }, [r.stateId ? O.pill(UI, r.stateId, r.text) : el("span", { text: r.text }),
          r.reason ? el("span", { class: "failure-reason", text: clip(r.reason, REASON_CHARS) }) : null]),
      ], r.reason);
    }) : [el("p", { class: "list-empty", text: "No history yet. Reviews, skips and merges show up here as PRX sees them." })];
    nodes.push(el("section", {}, [
      el("div", { class: "section-head" }, [el("h2", { text: "Recent activity" }), link("History", function () { app.go("history"); })]),
      el("div", { class: "panel list" }, recent),
    ]));
    let usage;
    if (m.week) {
      usage = el("div", { class: "stats" }, [
        stat(m.week.tokensText, "Tokens", m.week.breakdown, function () { app.go("usage"); }),
        stat(m.week.cost || "—", "Reported cost", m.week.cost ? null : "No engine reported a cost", function () { app.go("usage"); }),
        stat(m.week.runs, "Runs", m.week.withoutUsage ? m.week.withoutUsage + " without usage data" : null, function () { app.go("usage"); }),
      ]);
    } else if (m.usageError) {
      // Say what went wrong (as text) and offer another go.
      usage = el("div", { class: "list-empty usage-error", role: "alert" }, [
        el("p", { text: "Couldn't load token usage: " + m.usageError }),
        UI.button("Try again", actions.retry, "small"),
      ]);
    } else {
      usage = el("p", { class: "list-empty" }, UI.rich(m.usageUnsupported ? "Update the PRX daemon to see token usage (it has no `/usage` endpoint yet)."
        : "Token usage is unavailable right now."));
    }
    nodes.push(el("section", {}, [
      el("div", { class: "section-head" }, [el("h2", { text: "Last 7 days" }), link("Usage & stats", function () { app.go("usage"); })]),
      usage,
    ]));
    return nodes;
  }

  renderers.dashboard = function (rootNode, app) {
    const body = el("div", { class: "overview-body", "aria-busy": "true" }, [el("div", { class: "skeleton" }, [0, 1, 2].map(function () { return el("div", { class: "skeleton-row" }); }))]);
    rootNode.append(UI.header("Dashboard", "What PRX is doing across your watched repos."), body);
    let last = null;
    // The pause's Start / Resume controls (overview.js), kept across redraws.
    const pause = O.pauseControls(UI, bridge, function () { return live.refresh(); });
    function draw() {
      if (!last) return;
      body.replaceChildren.apply(body, build(app, dashboardModel(last[0], last[1], last[2].usage, last[2].error, Date.now()), briefs,
        { pause: pause, config: last[3], retry: function () { live.refresh(); } }));
    }
    const briefs = root.prxBrief.controller(app, bridge, draw, function () { live.refresh(); });
    const live = O.poller(app, function () {
      const usage = bridge.call("usage.get", QUERIES.usage).then(function (u) { return { usage: u, error: null }; },
        function (error) { if (O.isOffline(error)) throw error; return { usage: null, error: error }; });
      // The first-run state needs the watched repos: ask for the config
      // too until the app has loaded it.
      const config = app.loaded() ? Promise.resolve(null) : bridge.getConfig().then(null, function () { return null; });
      return Promise.all([bridge.call("status.get", QUERIES.status), bridge.call("history.list", QUERIES.history), usage, config]);
    }, function (error, values) {
      body.removeAttribute("aria-busy");
      if (error) {
        last = null;
        body.replaceChildren(O.isOffline(error) ? O.offline(UI, live.refresh) : O.failure(UI, error, live.refresh));
        return;
      }
      last = values;
      briefs.update(values[0]);
      draw();
    });
    live.refresh();
    return live;
  };
})(this);
