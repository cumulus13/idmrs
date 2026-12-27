// idmrs web panel. Server data is only ever inserted with textContent.
"use strict";
(function () {
  const $ = (id) => document.getElementById(id);
  const el = (tag, props, ...kids) => {
    const e = Object.assign(document.createElement(tag), props || {});
    e.append(...kids.filter((k) => k != null));
    return e;
  };
  const store = {
    get: (k) => { try { return localStorage.getItem(k); } catch (e) { return null; } },
    set: (k, v) => { try { localStorage.setItem(k, v); } catch (e) { /* private mode */ } },
  };
  const state = { filter: "all", selected: new Set(), data: null, seq: 0, first: true, unread: 0, events: [], session: null, timer: 0 };

  // ---- theme
  const media = window.matchMedia("(prefers-color-scheme: dark)");
  function applyTheme() {
    const mode = store.get("idmrs-theme") || "auto";
    document.documentElement.dataset.theme = mode === "auto" ? (media.matches ? "dark" : "light") : mode;
    $("theme").textContent = { auto: "◐ Auto", light: "☀ Light", dark: "☾ Dark" }[mode];
    drawChart();
  }

  // ---- helpers
  function bytes(n) {
    if (n == null) return "–";
    const u = ["B", "KB", "MB", "GB", "TB"];
    let i = 0;
    while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
    return n.toFixed(i === 0 || n >= 100 ? 0 : 1) + " " + u[i];
  }
  const rate = (n) => (n == null ? "–" : bytes(n) + "/s");
  function toast(message, bad) {
    const t = el("div", { className: "toast" + (bad ? " bad" : ""), textContent: message });
    $("toasts").append(t);
    setTimeout(() => t.remove(), bad ? 8000 : 4000);
  }
  async function api(path, body) {
    const opt = { credentials: "same-origin", headers: {} };
    if (body !== undefined) {
      opt.method = "POST";
      opt.headers = { "Content-Type": "application/json", "X-Requested-With": "idmrs" };
      opt.body = JSON.stringify(body);
    }
    const res = await fetch(path, opt);
    let data = {};
    try { data = await res.json(); } catch (e) { /* empty */ }
    if (res.status === 401 && path !== "/api/login") { showLogin(); throw new Error("signed out"); }
    if (!res.ok) throw new Error(data.error || "HTTP " + res.status);
    return data;
  }
  const report = (e) => { if (e.message !== "signed out") toast(e.message, true); };

  // ---- session
  function showLogin() {
    clearTimeout(state.timer);
    $("app").hidden = true;
    $("login").hidden = false;
    $("l-pass").focus();
  }
  async function start() {
    const s = await (await fetch("/api/session", { credentials: "same-origin" })).json();
    state.session = s;
    if (!s.authenticated) return showLogin();
    $("login").hidden = true;
    $("app").hidden = false;
    $("logout").hidden = !s.password_set;
    $("pw-current").hidden = !s.password_set;
    $("pw-hint").textContent = s.password_set
      ? "Changing it signs out every other browser."
      : "No password set. After setting one, API clients without a session need a token.";
    poll();
  }

  // ---- polling
  async function poll() {
    clearTimeout(state.timer);
    try {
      const d = await api("/api/state?since=" + state.seq);
      // The agent restarted: its event counter began again.
      if (d.seq < state.seq) { state.seq = 0; state.first = true; state.events = []; return poll(); }
      state.data = d;
      $("conn").textContent = "";
      receive(d.events);
      state.seq = d.seq;
      render();
    } catch (e) {
      if (e.message === "signed out") return;
      $("conn").textContent = "agent unreachable";
    }
    state.timer = setTimeout(poll, document.hidden ? 5000 : 1000);
  }

  function receive(fresh) {
    for (const ev of fresh) {
      state.events.unshift(ev);
      if (state.first) continue;
      toast(ev.title + "\n" + ev.message, ev.kind === "failed" || ev.kind === "error");
      state.unread++;
      if (window.Notification && Notification.permission === "granted") {
        new Notification(ev.title, { body: ev.message, tag: "idmrs-" + ev.seq });
      }
    }
    state.events.length = Math.min(state.events.length, 200);
    if (fresh.length || state.first) {
      $("events").replaceChildren(...state.events.map((ev) =>
        el("li", {}, el("b", { textContent: ev.title }), el("span", { className: "muted", textContent: "  " + new Date(ev.time * 1000).toLocaleString() }), "\n" + ev.message)));
    }
    state.first = false;
  }

  // ---- chart
  let hover = null;
  function drawChart() {
    const canvas = $("chart");
    if (!canvas.clientWidth) return;
    const css = getComputedStyle(document.documentElement);
    const dpr = window.devicePixelRatio || 1;
    const w = canvas.clientWidth, h = canvas.clientHeight, left = 70;
    canvas.width = w * dpr;
    canvas.height = h * dpr;
    const g = canvas.getContext("2d");
    g.scale(dpr, dpr);
    const series = (state.data && state.data.series) || [];
    const max = Math.max(1024, ...series.map((p) => p[1])) * 1.1;
    g.font = "11px system-ui, sans-serif";
    g.strokeStyle = css.getPropertyValue("--line");
    g.fillStyle = css.getPropertyValue("--muted");
    for (let i = 0; i <= 4; i++) {
      const y = 8 + ((h - 16) * i) / 4;
      g.beginPath(); g.moveTo(left, y); g.lineTo(w, y); g.stroke();
      g.fillText(rate((max * (4 - i)) / 4), 0, y + 4);
    }
    if (series.length < 2) return;
    const x = (i) => left + ((w - left) * (i + 600 - series.length)) / 599;
    const y = (v) => h - 8 - ((h - 16) * v) / max;
    g.beginPath();
    series.forEach((p, i) => g[i ? "lineTo" : "moveTo"](x(i), y(p[1])));
    g.strokeStyle = css.getPropertyValue("--accent");
    g.lineWidth = 2;
    g.stroke();
    g.lineTo(x(series.length - 1), h - 8);
    g.lineTo(x(0), h - 8);
    g.globalAlpha = 0.18;
    g.fillStyle = css.getPropertyValue("--accent");
    g.fill();
    g.globalAlpha = 1;
    let tip = "\u00a0";
    if (hover != null) {
      const i = Math.round(((hover - left) / (w - left)) * 599) - (600 - series.length);
      if (series[i]) {
        g.fillRect(x(i) - 3, y(series[i][1]) - 3, 6, 6);
        tip = new Date(series[i][0] * 1000).toLocaleTimeString() + ": " + rate(series[i][1]);
      }
    }
    $("chart-tip").textContent = tip;
  }

  // ---- table
  const FILTERS = [["all", "All"], ["active", "Active"], ["queued", "Queued"], ["completed", "Completed"], ["failed", "Failed"], ["sent", "Sent"]];
  const fileName = (j) => {
    const saved = j.download && j.download.saveas;
    const s = saved || j.output || (j.url || "").split(/[?#]/)[0];
    return s.split(/[\\/]/).filter(Boolean).pop() || j.url;
  };
  const rows = new Map();
  function makeRow(id) {
    const check = el("input", { type: "checkbox", ariaLabel: "Select" });
    check.addEventListener("change", () => { check.checked ? state.selected.add(id) : state.selected.delete(id); buttons(); });
    const r = { check, name: el("div", { className: "name" }), url: el("div", { className: "name muted" }), badge: el("span"), err: el("div", { className: "error" }),
      done: el("td"), speed: el("td"), added: el("td") };
    r.tr = el("tr", {}, el("td", {}, check), el("td", {}, r.name, r.url), el("td", {}, r.badge, r.err), r.done, r.speed, r.added);
    return r;
  }
  function render() {
    const d = state.data;
    if (!d) return;
    $("s-speed").textContent = rate(d.speed);
    for (const k of ["active", "queued", "completed", "failed"]) $("s-" + k).textContent = d.counts[k] || 0;
    $("q-pause").textContent = d.queue.paused ? "▶ Resume queue" : "⏸ Pause queue";
    if (document.activeElement !== $("q-max")) $("q-max").value = d.queue.max_active;
    $("q-max").disabled = !d.watcher;
    const warn = !d.watcher ? "IDM log tracking is off: progress, speed, completion and slot limits are unavailable."
      : d.queue.paused ? "The queue is paused: new links are held until you resume it." : "";
    $("warn").textContent = warn;
    $("warn").hidden = !warn;
    $("unread").hidden = !state.unread;
    $("unread").textContent = state.unread;

    $("filters").replaceChildren(...FILTERS.map(([key, label]) => {
      const n = key === "all" ? d.jobs.length : d.counts[key] || 0;
      const b = el("button", { className: "chip" + (state.filter === key ? " on" : ""), textContent: label + " " + n });
      b.addEventListener("click", () => { state.filter = key; state.selected.clear(); render(); });
      return b;
    }));

    // queue order first, then newest first
    const list = d.jobs.filter((j) => state.filter === "all" || j.group === state.filter)
      .sort((a, b) => (a.position || b.position ? (a.position || 1e9) - (b.position || 1e9) : (b.time || 0) - (a.time || 0)));
    const body = $("rows"), seen = new Set();
    list.forEach((j, index) => {
      let r = rows.get(j.id);
      if (!r) rows.set(j.id, (r = makeRow(j.id)));
      seen.add(j.id);
      r.name.textContent = fileName(j);
      r.url.textContent = r.url.title = j.url;
      r.badge.textContent = j.state + (j.position ? " #" + j.position : "");
      r.badge.className = "badge g-" + j.group;
      r.err.textContent = j.error || "";
      r.done.textContent = bytes(j.download && j.download.downloaded);
      r.speed.textContent = rate(j.speed);
      r.added.textContent = j.time ? new Date(j.time * 1000).toLocaleTimeString() : "–";
      r.check.checked = state.selected.has(j.id);
      // only move rows that are out of place, so focus and text selection survive
      if (body.children[index] !== r.tr) body.insertBefore(r.tr, body.children[index] || null);
    });
    for (const [id, r] of rows) if (!seen.has(id)) { r.tr.remove(); rows.delete(id); state.selected.delete(id); }
    $("empty").hidden = list.length > 0;

    $("idm-rows").replaceChildren(...d.downloads.map((x) => el("tr", {},
      el("td", { className: "name", textContent: x.saveas || x.url || "–", title: x.url || "" }),
      el("td", { textContent: x.state }), el("td", { textContent: bytes(x.downloaded) }), el("td", { textContent: rate(x.speed) }))));
    buttons();
    drawChart();
  }
  function buttons() {
    document.querySelectorAll("[data-act]").forEach((b) => (b.disabled = state.selected.size === 0));
    $("all").checked = rows.size > 0 && state.selected.size === rows.size;
  }

  async function act(action) {
    let deleteFiles = false;
    if (action === "delete") {
      if (!confirm("Remove " + state.selected.size + " job(s) AND permanently delete their completed files?")) return;
      deleteFiles = true;
      action = "remove";
    } else if (action === "remove" && !confirm("Remove " + state.selected.size + " job(s) from the list? Files stay; IDM is not touched.")) {
      return;
    }
    try {
      const r = await api("/api/action", { action, ids: [...state.selected], delete_files: deleteFiles });
      r.problems.forEach((p) => toast(p, true));
      if (deleteFiles) toast(r.files_deleted + " file(s) deleted");
      poll();
    } catch (e) { report(e); }
  }

  // ---- settings
  async function loadSettings() {
    try {
      const s = await api("/api/settings"), f = $("form-notify");
      f.querySelectorAll("[name=events]").forEach((c) => (c.checked = s.events.includes(c.value)));
      for (const k of ["ntfy_url", "ntfy_topic", "gntp_host", "gntp_port", "telegram_chat"]) f.elements[k].value = s[k];
      f.querySelectorAll("[data-secret]").forEach((i) => { i.value = ""; i.placeholder = s[i.name + "_set"] ? "saved (empty = keep)" : "not set"; });
    } catch (e) { report(e); }
  }
  async function saveSettings() {
    const f = $("form-notify");
    const body = { events: [...f.querySelectorAll("[name=events]:checked")].map((c) => c.value) };
    for (const k of ["ntfy_url", "ntfy_topic", "gntp_host", "telegram_chat"]) body[k] = f.elements[k].value;
    body.gntp_port = Number(f.elements.gntp_port.value) || 23053;
    f.querySelectorAll("[data-secret]").forEach((i) => (body[i.name] = i.value === "-" ? null : i.value));
    await api("/api/settings", body);
    await loadSettings();
  }

  // ---- wiring
  function tab(name) {
    document.querySelectorAll("[data-page]").forEach((p) => (p.hidden = p.dataset.page !== name));
    document.querySelectorAll("[data-tab]").forEach((t) => t.classList.toggle("on", t.dataset.tab === name));
    if (name === "events") { state.unread = 0; render(); }
    if (name === "settings") loadSettings();
    if (name === "downloads") drawChart();
  }
  document.querySelectorAll("[data-tab]").forEach((t) => t.addEventListener("click", () => tab(t.dataset.tab)));
  document.querySelectorAll("[data-close]").forEach((b) => b.addEventListener("click", () => b.closest("dialog").close()));
  document.querySelectorAll("[data-act]").forEach((b) => b.addEventListener("click", () => act(b.dataset.act)));
  $("theme").addEventListener("click", () => {
    const next = { auto: "light", light: "dark", dark: "auto" }[store.get("idmrs-theme") || "auto"];
    store.set("idmrs-theme", next);
    applyTheme();
  });
  media.addEventListener("change", applyTheme);
  window.addEventListener("resize", drawChart);
  $("chart").addEventListener("mousemove", (e) => { hover = e.offsetX; drawChart(); });
  $("chart").addEventListener("mouseleave", () => { hover = null; drawChart(); });
  $("all").addEventListener("change", (e) => {
    for (const id of rows.keys()) e.target.checked ? state.selected.add(id) : state.selected.delete(id);
    render();
  });
  $("form-login").addEventListener("submit", async (e) => {
    e.preventDefault();
    $("l-error").textContent = "";
    try {
      await api("/api/login", { password: $("l-pass").value });
      $("l-pass").value = "";
      start();
    } catch (err) { $("l-error").textContent = err.message; }
  });
  $("logout").addEventListener("click", () => api("/api/logout", {}).then(showLogin).catch(report));
  $("q-pause").addEventListener("click", () => api("/api/queue", { paused: !state.data.queue.paused }).then(poll).catch(report));
  $("q-max").addEventListener("change", (e) => api("/api/queue", { max_active: Number(e.target.value) }).then(poll).catch(report));
  $("ask-notify").addEventListener("click", async () => {
    if (!window.Notification) return toast("Browsers allow notifications only over https or on localhost.", true);
    toast("Browser notifications: " + (await Notification.requestPermission()));
  });
  $("add").addEventListener("click", () => { $("a-error").textContent = ""; $("dlg-add").showModal(); });
  $("form-add").addEventListener("submit", async (e) => {
    e.preventDefault();
    const form = e.target, body = { urls: $("a-urls").value.split(/\r?\n/).map((s) => s.trim()).filter((s) => s && !s.startsWith("#")) };
    for (const i of form.querySelectorAll("input[name]")) {
      if (i.type === "checkbox") { if (i.checked) body[i.name] = true; } else if (i.value) body[i.name] = i.value;
    }
    try {
      const r = await api("/api/add", body);
      toast(r.queued + " link(s) queued");
      form.reset();
      $("dlg-add").close();
      poll();
    } catch (err) { $("a-error").textContent = err.message; }
  });
  $("purge").addEventListener("click", () => $("dlg-purge").showModal());
  $("form-purge").addEventListener("submit", async (e) => {
    e.preventDefault();
    const f = e.target;
    const groups = [...f.querySelectorAll("[name=groups]:checked")].map((c) => c.value);
    const deleteFiles = f.elements.delete_files.checked;
    if (deleteFiles && !confirm("Permanently delete the completed files?")) return;
    try {
      const r = await api("/api/purge", { groups, delete_files: deleteFiles });
      toast(r.changed + " job(s) purged, " + r.files_deleted + " file(s) deleted");
      r.problems.forEach((p) => toast(p, true));
      $("dlg-purge").close();
      f.reset();
      poll();
    } catch (err) { report(err); }
  });
  $("form-password").addEventListener("submit", async (e) => {
    e.preventDefault();
    if ($("p-new").value !== $("p-again").value) return toast("passwords do not match", true);
    try {
      await api("/api/password", { current: $("p-current").value, new: $("p-new").value });
      e.target.reset();
      toast("Password saved");
      start();
    } catch (err) { report(err); }
  });
  $("form-notify").addEventListener("submit", (e) => { e.preventDefault(); saveSettings().then(() => toast("Saved")).catch(report); });
  $("test").addEventListener("click", async () => {
    try {
      await saveSettings();
      const r = await api("/api/notify/test", {});
      if (!r.results.length) toast("No channel is configured", true);
      r.results.forEach((x) => toast(x.channel + ": " + (x.error || "sent"), !!x.error));
    } catch (e) { report(e); }
  });

  applyTheme();
  tab("downloads");
  start().catch(() => ($("conn").textContent = "agent unreachable"));
})();
