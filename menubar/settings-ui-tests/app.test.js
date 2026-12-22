// The app shell's navigation (design D16), run against a tiny fake DOM:
// grouped sidebar, opening on #page=, prxApp.go, the settings draft
// surviving trips to Overview pages, and polling only the visible page.
// Also freshness: prxApp.refresh() (the host's push), app.bump(), the
// Refresh button and ⌘R, and the daemon indicator on Settings pages.
"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

class FakeElement {
  constructor(tag) {
    this.tagName = tag.toUpperCase();
    this.children = [];
    this.attrs = {};
    this.dataset = {};
    this.listeners = {};
    this.className = "";
    this.textContent = "";
    this.disabled = false;
    this.hidden = false;
    this.scrollTop = 0;
  }
  get classList() {
    const self = this;
    const list = () => self.className.split(/\s+/).filter(Boolean);
    return {
      contains: (c) => list().includes(c),
      toggle: (c, on) => {
        const has = list().includes(c);
        if (on === undefined) on = !has;
        self.className = (on ? list().concat(has ? [] : [c]) : list().filter((x) => x !== c)).join(" ");
      },
      add: (c) => { if (!list().includes(c)) self.className = list().concat([c]).join(" "); },
      remove: (c) => { self.className = list().filter((x) => x !== c).join(" "); },
    };
  }
  setAttribute(k, v) {
    this.attrs[k] = String(v);
    if (k === "class") this.className = String(v);
    if (k.startsWith("data-")) this.dataset[k.slice(5)] = String(v);
  }
  getAttribute(k) { return this.attrs[k]; }
  removeAttribute(k) { delete this.attrs[k]; }
  append(...c) { this.children.push(...c); }
  replaceChildren(...c) { this.children = c; }
  addEventListener(t, f) { (this.listeners[t] = this.listeners[t] || []).push(f); }
  fire(t) { (this.listeners[t] || []).forEach((f) => f({ preventDefault() {} })); }
  focus() {}
  blur() {}
  scrollIntoView() {}
}

function boot(hash) {
  const ids = {};
  ["page", "save-status", "save-note", "save", "revert", "daemon", "refresh", "refresh-status", "nav"].forEach((id) => { ids[id] = new FakeElement(id === "nav" ? "nav" : "div"); });
  const body = new FakeElement("body");
  const docListeners = {};
  const document = {
    body, activeElement: body, visibilityState: "visible",
    getElementById: (id) => ids[id],
    querySelectorAll: (sel) => (sel === "#nav button" ? ids.nav.children.filter((c) => c.tagName === "BUTTON") : []),
    createElement: (tag) => new FakeElement(tag),
    addEventListener: (t, f) => { (docListeners[t] = docListeners[t] || []).push(f); },
  };
  const winListeners = {};
  const rendered = [];
  const polls = { history: 0, prs: 0 };
  // The `prs` page's refreshes stay in flight until the test resolves them.
  const pending = [];
  const config = { path: "/x/config.yml", yaml: "defaults: {}\n", config_revision: 1, raw: { defaults: { engine: "pi", poll_interval_minutes: 15 }, repos: [] } };
  // Every bridge call by method, and per-method answers a test sets
  // (a function; it may throw to fail the call).
  const calls = [];
  const answers = {};
  const loads = { config: 0 };
  const timers = [];
  const el = (tag, attrs, children) => {
    const node = new FakeElement(tag);
    Object.entries(attrs || {}).forEach(([k, v]) => {
      if (v === undefined || v === null || v === false) return;
      if (k === "text") node.textContent = v;
      else if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
      else node.setAttribute(k, v);
    });
    (children || []).forEach((c) => { if (c) node.append(c); });
    return node;
  };
  const settingsPage = (id) => function (root, app) { rendered.push(id); root.append(el("p", { text: id + ":" + app.draft().defaults.poll_interval_minutes })); };
  const window = {
    location: { hash: hash || "" },
    addEventListener: (t, f) => { (winListeners[t] = winListeners[t] || []).push(f); },
    prxBridge: {
      getConfig: () => {
        loads.config += 1;
        if (answers["config.get"]) return new Promise((resolve) => resolve(answers["config.get"]()));
        return Promise.resolve(JSON.parse(JSON.stringify(config)));
      },
      call: (method) => {
        calls.push(method);
        if (answers[method]) return new Promise((resolve) => resolve(answers[method]()));
        return Promise.resolve({ agents: [], configured: {} });
      },
      putConfig: () => Promise.resolve({ ok: true }),
    },
    prxFields: require("../settings-ui/fields.js"),
    prxSchema: require("../settings-ui/schema.js"),
    prxForm: { el, icon: () => el("svg"), button: (t, f, c) => el("button", { text: t, onclick: f, class: c }), empty: (i, t) => el("div", { text: t }) },
    prxPageRenderers: {
      general: settingsPage("general"),
      review: settingsPage("review"),
      dashboard: function () { rendered.push("dashboard"); return null; },
      history: function () { rendered.push("history"); return { refresh: () => { polls.history += 1; } }; },
      prs: function () {
        rendered.push("prs");
        return { refresh: () => { polls.prs += 1; return new Promise((resolve) => { pending.push(resolve); }); } };
      },
    },
  };
  let tick = null;
  const context = { window, document, console, setInterval: (f) => { tick = f; }, Promise, JSON, Object,
    setTimeout: (f, ms) => { timers.push({ run: f, ms: ms, cleared: false }); return timers.length; },
    clearTimeout: (id) => { if (timers[id - 1]) timers[id - 1].cleared = true; } };
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "../settings-ui/app.js"), "utf8"), context);
  return { window, document, ids, body, rendered, polls, pending, config, calls, answers, loads, timers,
    count: (method) => calls.filter((m) => m === method).length,
    // Run the timers set for `ms` that were not cancelled, once.
    runTimers: (ms) => timers.filter((t) => t.ms === ms && !t.cleared).forEach((t) => { t.cleared = true; t.run(); }),
    tick: () => tick(), fireWindow: (t) => (winListeners[t] || []).forEach((f) => f()),
    fireDoc: (t, e) => (docListeners[t] || []).forEach((f) => f(e)) };
}

const settle = () => new Promise((resolve) => setImmediate(resolve));

test("the sidebar shows Overview and Settings groups", async () => {
  const w = boot("");
  await settle();
  const nav = w.ids.nav.children;
  const headers = nav.filter((c) => c.tagName === "P").map((c) => c.textContent);
  assert.deepEqual(headers, ["Overview", "Settings"]);
  const order = nav.map((c) => (c.tagName === "P" ? "#" + c.textContent : c.dataset.page));
  assert.deepEqual(order.slice(0, 6), ["#Overview", "dashboard", "prs", "history", "usage", "#Settings"]);
  // No hash: the settings window's old behavior, General.
  assert.equal(w.window.prxApp.state.page, "general");
});

test("the window opens on #page= and switches with prxApp.go / hashchange", async () => {
  const w = boot("#page=dashboard");
  assert.equal(w.window.prxApp.state.page, "dashboard");
  assert.equal(w.ids.page.dataset.page, "dashboard");
  await settle();
  // Loading the config doesn't re-mount an Overview page.
  assert.deepEqual(w.rendered, ["dashboard"]);
  assert.ok(w.body.classList.contains("overview"));
  w.window.prxApp.go("general");
  assert.equal(w.window.prxApp.state.page, "general");
  assert.ok(!w.body.classList.contains("overview"));
  w.window.location.hash = "#page=history";
  w.fireWindow("hashchange");
  assert.equal(w.window.prxApp.state.page, "history");
  const current = w.ids.nav.children.filter((c) => c.attrs["aria-current"] === "page").map((c) => c.dataset.page);
  assert.deepEqual(current, ["history"]);
});

test("unsaved settings survive a trip to an Overview page", async () => {
  const w = boot("#page=general");
  await settle();
  const app = w.window.prxApp.app;
  app.draft().defaults.poll_interval_minutes = 5;
  app.changed("defaults.poll_interval_minutes");
  assert.equal(w.ids.save.disabled, false);
  app.go("history");
  // The save bar stays dirty (and so visible) on Overview pages.
  assert.ok(w.body.classList.contains("dirty"));
  assert.ok(w.body.classList.contains("overview"));
  app.go("general");
  assert.equal(app.draft().defaults.poll_interval_minutes, 5);
  assert.equal(app.isDirty(), true);
  assert.equal(w.ids.save.disabled, false);
  assert.equal(w.ids["save-status"].textContent, "Unsaved changes");
  assert.equal(w.ids.page.children[0].textContent, "general:5");
  // A focus refresh never replaces a dirty draft.
  w.fireWindow("focus");
  await settle();
  assert.equal(app.draft().defaults.poll_interval_minutes, 5);
});

test("only the visible, current Overview page polls", async () => {
  const w = boot("#page=history");
  await settle();
  w.tick();
  assert.equal(w.polls.history, 1);
  w.document.visibilityState = "hidden";
  w.tick();
  assert.equal(w.polls.history, 1);
  w.document.visibilityState = "visible";
  w.fireDoc("visibilitychange");
  assert.equal(w.polls.history, 2);
  w.window.prxApp.go("general");
  w.tick();
  assert.equal(w.polls.history, 2);
  // Mount ids let async answers for a replaced page be dropped.
  const app = w.window.prxApp.app;
  const mount = app.mount();
  assert.equal(app.isMounted(mount), true);
  app.go("history");
  assert.equal(app.isMounted(mount), false);
  // Per-page view state survives re-mounts.
  app.view("history").filter = "x";
  app.go("general");
  assert.equal(app.view("history").filter, "x");
});

// ---- freshness ---------------------------------------------------------------

const offline = () => { throw Object.assign(new Error("connection refused"), { kind: "offline" }); };

test("prxApp.refresh() refreshes the visible Overview page, joining a refresh in flight", async () => {
  const w = boot("#page=prs");
  await settle();
  const app = w.window.prxApp;
  app.refresh();
  app.refresh();
  app.refresh();
  assert.equal(w.polls.prs, 1, "pushes during a refresh in flight start no other");
  // The page's own poll joins it too.
  w.tick();
  assert.equal(w.polls.prs, 1);
  w.pending.splice(0).forEach((resolve) => resolve());
  await settle();
  app.refresh();
  assert.equal(w.polls.prs, 2);
  w.pending.splice(0).forEach((resolve) => resolve());
  await settle();
  // A hidden window asks nothing; it catches up when it is shown.
  w.document.visibilityState = "hidden";
  app.refresh();
  assert.equal(w.polls.prs, 2);
  // An Overview page never needs the settings status read.
  assert.equal(w.count("status.get"), 0);
});

test("prxApp.refresh() on a Settings page updates the daemon indicator and the page's hook, never the draft", async () => {
  const w = boot("#page=general");
  await settle();
  const app = w.window.prxApp.app;
  const seen = [];
  app.onRefresh((status, error) => { seen.push(error ? "error:" + error.kind : "status:" + status.paused_until); });
  app.draft().defaults.poll_interval_minutes = 5;
  app.changed("defaults.poll_interval_minutes");
  const renders = w.rendered.length;
  w.answers["status.get"] = () => ({ paused_until: "soon" });
  w.window.prxApp.refresh();
  w.window.prxApp.refresh();
  assert.equal(w.count("status.get"), 1, "one read in flight at a time");
  await settle();
  assert.deepEqual(seen, ["status:soon"]);
  assert.equal(w.ids.daemon.textContent, "Daemon running");
  w.answers["status.get"] = offline;
  w.window.prxApp.refresh();
  await settle();
  assert.deepEqual(seen, ["status:soon", "error:offline"]);
  assert.equal(w.ids.daemon.textContent, "Daemon not running");
  assert.equal(w.ids.daemon.className, "daemon off");
  // The edit is untouched and the page was not drawn again.
  assert.equal(app.draft().defaults.poll_interval_minutes, 5);
  assert.equal(app.isDirty(), true);
  assert.equal(w.rendered.length, renders);
  assert.equal(w.loads.config, 1);
  // The hook belongs to the page that set it.
  app.go("review");
  w.answers["status.get"] = () => ({});
  w.window.prxApp.refresh();
  await settle();
  assert.equal(seen.length, 2);
  assert.equal(w.ids.daemon.textContent, "Daemon running");
});

test("a status read notices a config revision this window is not showing", async () => {
  const w = boot("#page=general");
  await settle();
  const app = w.window.prxApp.app;
  // Clean form: it re-loads in place.
  w.config.config_revision = 2;
  w.config.raw.defaults.poll_interval_minutes = 30;
  w.answers["status.get"] = () => ({ config_revision: 2 });
  w.window.prxApp.refresh();
  await settle();
  assert.equal(app.draft().defaults.poll_interval_minutes, 30);
  assert.equal(w.ids.page.children[0].textContent, "general:30");
  // Same revision: nothing is loaded again.
  const loads = w.loads.config;
  w.window.prxApp.refresh();
  await settle();
  assert.equal(w.loads.config, loads);
  // Unsaved edits: kept, and the save bar says the file changed.
  app.draft().defaults.poll_interval_minutes = 5;
  app.changed("defaults.poll_interval_minutes");
  w.answers["status.get"] = () => ({ config_revision: 3 });
  w.window.prxApp.refresh();
  await settle();
  assert.equal(app.draft().defaults.poll_interval_minutes, 5);
  assert.equal(w.loads.config, loads);
  assert.match(w.ids["save-note"].textContent, /changed outside this window/);
});

test("the 10 s poll keeps the daemon indicator current on a Settings page", async () => {
  const w = boot("#page=general");
  await settle();
  assert.equal(w.ids.daemon.textContent, "Daemon running");
  w.answers["status.get"] = offline;
  w.tick();
  await settle();
  assert.equal(w.ids.daemon.textContent, "Daemon not running");
  // An error from a running daemon is not "offline".
  w.answers["status.get"] = () => ({});
  w.tick();
  await settle();
  assert.equal(w.ids.daemon.textContent, "Daemon running");
  w.answers["status.get"] = () => { throw Object.assign(new Error("state file is corrupt"), { kind: "daemon" }); };
  w.tick();
  await settle();
  assert.equal(w.ids.daemon.textContent, "Daemon running");
  // A hidden window does not ask.
  const asked = w.count("status.get");
  w.document.visibilityState = "hidden";
  w.tick();
  assert.equal(w.count("status.get"), asked);
});

test("app.bump() refreshes now and at 1, 3 and 6 s, while the page stays mounted", async () => {
  const w = boot("#page=history");
  await settle();
  const app = w.window.prxApp.app;
  app.bump();
  assert.equal(w.polls.history, 1);
  assert.deepEqual(w.timers.filter((t) => !t.cleared).map((t) => t.ms), [1000, 3000, 6000]);
  w.runTimers(1000);
  assert.equal(w.polls.history, 2);
  // Leaving the page cancels what is left.
  app.go("general");
  assert.equal(w.timers.filter((t) => !t.cleared).length, 0);
  app.go("history");
  // Even a timer that still fires does nothing for another mount.
  w.timers.forEach((t) => t.run());
  assert.equal(w.polls.history, 2);
  // A second bump replaces the first one's timers.
  app.bump();
  app.bump();
  assert.equal(w.polls.history, 4);
  assert.equal(w.timers.filter((t) => !t.cleared).length, 3);
  w.runTimers(1000);
  w.runTimers(3000);
  w.runTimers(6000);
  assert.equal(w.polls.history, 7);
});

test("app.bump() asks the page again even while a refresh is in flight", async () => {
  const w = boot("#page=prs");
  await settle();
  w.window.prxApp.refresh();
  assert.equal(w.polls.prs, 1);
  // The answer on its way may predate the action: the page is asked again
  // (overview.js poller fetches once more when it lands).
  w.window.prxApp.app.bump();
  assert.equal(w.polls.prs, 2);
});

test("app.bump() on a Settings page reads the status for the page's hook", async () => {
  const w = boot("#page=general");
  await settle();
  let seen = 0;
  w.window.prxApp.app.onRefresh(() => { seen += 1; });
  w.window.prxApp.app.bump();
  await settle();
  w.runTimers(1000);
  await settle();
  assert.equal(seen, 2);
  assert.equal(w.count("status.get"), 2);
});

test("Refresh on an Overview page asks it again, tells the menu, and says when it is done", async () => {
  const w = boot("#page=prs");
  await settle();
  // A host without `app.refresh` is fine.
  w.answers["app.refresh"] = () => { throw Object.assign(new Error("unknown method app.refresh"), { kind: "bad_request" }); };
  const button = w.ids.refresh;
  assert.equal(button.children.length, 1, "the button carries the refresh icon");
  button.fire("click");
  assert.equal(button.attrs["aria-busy"], "true");
  assert.equal(w.polls.prs, 1);
  assert.equal(w.count("app.refresh"), 1);
  // A second click while busy starts nothing.
  button.fire("click");
  assert.equal(w.polls.prs, 1);
  assert.equal(w.count("app.refresh"), 1);
  w.pending.splice(0).forEach((resolve) => resolve());
  await settle();
  assert.equal(button.attrs["aria-busy"], undefined);
  assert.equal(w.ids["refresh-status"].textContent, "Updated just now");
  assert.equal(w.ids["refresh-status"].hidden, false);
  assert.equal(w.loads.config, 1, "an Overview page reads the daemon, not the config");
  // The note goes away by itself.
  w.runTimers(4000);
  assert.equal(w.ids["refresh-status"].textContent, "");
  assert.equal(w.ids["refresh-status"].hidden, true);
});

test("Refresh on a clean Settings page re-loads the config and what is installed", async () => {
  const w = boot("#page=general");
  await settle();
  const app = w.window.prxApp.app;
  w.config.raw.defaults.poll_interval_minutes = 45;
  const found = w.count("discover.agents");
  await w.window.prxApp.refreshNow();
  await settle();
  assert.equal(w.loads.config, 2);
  assert.equal(app.draft().defaults.poll_interval_minutes, 45);
  assert.equal(w.ids.page.children[0].textContent, "general:45");
  assert.equal(w.count("discover.agents"), found + 1);
  assert.equal(w.count("discover.repos"), 0, "the repository list is only fetched for Repos & Orgs");
  assert.equal(w.ids["refresh-status"].textContent, "Updated just now");
  assert.equal(w.ids.refresh.attrs["aria-busy"], undefined);
  // A failure says what went wrong, and the form stays.
  w.answers["config.get"] = () => { throw Object.assign(new Error("config.yml is unreadable"), { kind: "daemon" }); };
  await w.window.prxApp.refreshNow();
  assert.equal(w.ids["refresh-status"].textContent, "config.yml is unreadable");
  assert.equal(w.ids["refresh-status"].className, "refresh-status error");
  assert.equal(w.ids.refresh.attrs["aria-busy"], undefined);
  assert.equal(app.draft().defaults.poll_interval_minutes, 45);
  // Offline: the indicator already says so.
  w.answers["config.get"] = offline;
  await w.window.prxApp.refreshNow();
  assert.equal(w.ids.daemon.textContent, "Daemon not running");
  assert.equal(w.ids["refresh-status"].textContent, "");
});

test("Refresh on Repos & Orgs also fetches the repository list again", async () => {
  const w = boot("#page=general");
  w.window.prxPageRenderers.repos = function (root) { w.rendered.push("repos"); root.append(w.document.createElement("p")); };
  await settle();
  w.window.prxApp.go("repos");
  w.answers["discover.repos"] = () => ({ repos: [{ name: "acme/api" }] });
  await w.window.prxApp.refreshNow();
  assert.equal(w.count("discover.repos"), 1);
  assert.equal(w.window.prxApp.app.repos().list.length, 1);
  assert.equal(w.ids["refresh-status"].textContent, "Updated just now");
});

test("Refresh with unsaved edits keeps the draft and only notes an outside change", async () => {
  const w = boot("#page=general");
  await settle();
  const app = w.window.prxApp.app;
  app.draft().defaults.poll_interval_minutes = 5;
  app.changed("defaults.poll_interval_minutes");
  w.config.raw.defaults.poll_interval_minutes = 45;
  w.answers["status.get"] = () => ({ config_revision: 1 });
  await w.window.prxApp.refreshNow();
  assert.equal(w.loads.config, 1);
  assert.equal(app.draft().defaults.poll_interval_minutes, 5);
  assert.equal(app.isDirty(), true);
  assert.equal(w.window.prxApp.state.external, false);
  assert.equal(w.ids["refresh-status"].textContent, "Updated just now");
  w.answers["status.get"] = () => ({ config_revision: 2 });
  await w.window.prxApp.refreshNow();
  assert.equal(w.loads.config, 1);
  assert.equal(app.draft().defaults.poll_interval_minutes, 5);
  assert.equal(w.window.prxApp.state.external, true);
  assert.match(w.ids["save-note"].textContent, /changed outside this window/);
});

test("⌘R refreshes like the button, next to ⌘S", async () => {
  const w = boot("#page=history");
  await settle();
  let prevented = 0;
  const key = (k, extra) => Object.assign({ key: k, metaKey: true, shiftKey: false, altKey: false, preventDefault() { prevented += 1; } }, extra || {});
  w.fireDoc("keydown", key("r"));
  assert.equal(prevented, 1, "the web view's own reload would drop the draft");
  assert.equal(w.polls.history, 1);
  await settle();
  assert.equal(w.ids["refresh-status"].textContent, "Updated just now");
  // ⌘⇧R and a bare r are not ours.
  w.fireDoc("keydown", key("r", { shiftKey: true }));
  w.fireDoc("keydown", key("r", { metaKey: false }));
  assert.equal(prevented, 1);
  assert.equal(w.polls.history, 1);
});

test("window focus refreshes the current Overview page as well as the config", async () => {
  const w = boot("#page=history");
  await settle();
  w.fireWindow("focus");
  assert.equal(w.polls.history, 1);
  await settle();
  assert.equal(w.loads.config, 2);
  // The config did not change, so the page is not asked twice.
  assert.equal(w.polls.history, 1);
});

test("a new config revision redraws the Overview page once the config has loaded", async () => {
  const w = boot("#page=history");
  await settle();
  w.config.config_revision = 2;
  w.config.raw.defaults.poll_interval_minutes = 30;
  w.window.prxApp.configChanged(2);
  assert.equal(w.polls.history, 1, "at once, for what the daemon already shows");
  await settle();
  assert.equal(w.window.prxApp.app.loaded().config_revision, 2);
  assert.equal(w.polls.history, 2, "and again with the config it draws from");
  assert.deepEqual(w.rendered, ["history"], "without re-mounting it");
});
