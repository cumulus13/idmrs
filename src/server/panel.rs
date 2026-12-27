// File        : idmrs/src/server/panel.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : Web panel backend: login, queue control, delete/purge, events,
//               speed statistics and notification settings (`/api/*`).

use super::auth::{hash_password, verify_password, MIN_PASSWORD, SESSION_IDLE};
use super::*;
use crate::notify::{self, NotifySettings, EVENTS};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

const MAX_EVENTS: usize = 200;
const SERIES: usize = 600;
const RATE_WINDOW: Duration = Duration::from_secs(10);
const COOKIE: &str = "idmrs_session";

/// Persisted in `panel.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct PanelSettings {
    pub password: Option<String>, // argon2 PHC string
    pub queue_paused: bool,
    /// 0 = hand every link to IDM at once.
    pub max_active: usize,
    pub notify: NotifySettings,
}

impl PanelSettings {
    /// A damaged file must not silently disable the password, so it is an error.
    pub fn load(file: &std::path::Path) -> anyhow::Result<Self> {
        match std::fs::read(file) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| anyhow::anyhow!("{} is damaged ({e}); fix or delete it", file.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(anyhow::anyhow!("cannot read {}: {e}", file.display())),
        }
    }

    pub fn store(&self, file: &std::path::Path) -> io::Result<()> {
        write_private(file, &serde_json::to_vec_pretty(self)?)
    }
}

/// Set (Some) or clear (None) the web panel password in `file`.
pub fn set_panel_password(file: &std::path::Path, password: Option<&str>) -> anyhow::Result<()> {
    let mut settings = PanelSettings::load(file)?;
    settings.password = password.map(hash_password).transpose().map_err(anyhow::Error::msg)?;
    settings.store(file)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Event {
    seq: u64,
    time: f64,
    kind: &'static str,
    title: String,
    message: String,
}

#[derive(Default)]
pub(super) struct Events {
    list: VecDeque<Event>,
    seq: u64,
}

impl Events {
    pub fn push(&mut self, kind: &'static str, title: &str, message: &str) {
        self.seq += 1;
        if self.list.len() == MAX_EVENTS {
            self.list.pop_front();
        }
        self.list.push_back(Event { seq: self.seq, time: now(), kind, title: title.into(), message: message.into() });
    }
}

/// Speed from the growth of the `downl` counter in IDM's logs over RATE_WINDOW.
#[derive(Default)]
pub(super) struct Speed {
    samples: HashMap<String, VecDeque<(Instant, u64)>>,
    rates: HashMap<String, u64>,
    series: VecDeque<(f64, u64)>,
}

impl Speed {
    pub fn sample(&mut self, active: impl Iterator<Item = (String, u64)>) {
        let at = Instant::now();
        let mut seen = HashSet::new();
        for (log, bytes) in active {
            let q = self.samples.entry(log.clone()).or_default();
            if q.back().is_some_and(|&(_, b)| bytes < b) {
                q.clear(); // the download restarted
            }
            q.push_back((at, bytes));
            while q.front().is_some_and(|&(t, _)| at - t > RATE_WINDOW) {
                q.pop_front();
            }
            let rate = match (q.front(), q.back()) {
                (Some(&(t0, b0)), Some(&(t1, b1))) if t1 > t0 => ((b1 - b0) as f64 / (t1 - t0).as_secs_f64()) as u64,
                _ => 0,
            };
            self.rates.insert(log.clone(), rate);
            seen.insert(log);
        }
        self.samples.retain(|k, _| seen.contains(k));
        self.rates.retain(|k, _| seen.contains(k));
        if self.series.len() == SERIES {
            self.series.pop_front();
        }
        self.series.push_back((now(), self.rates.values().sum()));
    }
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn error(code: u16, message: &str) -> Response {
    reply(code, json!({"error": message}))
}

fn cookie(head: &Head) -> Option<&str> {
    head.header("Cookie")?.split(';').find_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

impl State {
    pub(super) fn password_set(&self) -> bool {
        lock(&self.settings).password.is_some()
    }

    /// A browser session that may change things: the custom header cannot be sent
    /// cross-site without a CORS preflight, which this server never approves.
    pub(super) fn session_ok(&self, head: &Head) -> bool {
        if !cookie(head).is_some_and(|c| self.sessions.check(c)) {
            return false;
        }
        head.method == "GET" || (head.header("X-Requested-With") == Some("idmrs") && same_origin(head))
    }

    pub(super) fn save_settings(&self) -> Result<(), String> {
        let Some(file) = &self.opts.settings_file else { return Ok(()) };
        let _guard = lock(&self.save_lock);
        let copy = lock(&self.settings).clone();
        copy.store(file).map_err(|e| format!("cannot save {}: {e}", file.display()))
    }

    pub(super) fn emit(&self, kind: &'static str, job_url: &str, detail: &str) {
        let title = match kind {
            "completed" => "Download complete",
            "failed" => "Download failed",
            _ => "Download removed in IDM",
        };
        let message = if detail.is_empty() { job_url.to_string() } else { format!("{job_url}\n{detail}") };
        lock(&self.events).push(kind, title, &message);
        if lock(&self.settings).notify.events.iter().any(|e| e == kind) {
            let _ = self.outbox.send((kind, title.to_string(), message));
        }
    }

    /// Runs on its own thread so a slow notification server never delays anything.
    pub(super) fn deliver(&self, inbox: Receiver<(&'static str, String, String)>) {
        while let Ok((kind, title, message)) = inbox.recv() {
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            let cfg = lock(&self.settings).notify.clone();
            for (channel, result) in notify::send(&cfg, kind, &title, &message) {
                if let Err(e) = result {
                    lock(&self.events).push("error", &format!("Notification via {channel} failed"), &e);
                }
            }
        }
    }

    fn snapshot(&self, since: u64) -> Value {
        let logs: HashMap<String, u64> = lock(&self.speed).rates.clone();
        let mut counts: HashMap<&str, usize> = HashMap::new();
        let jobs: Vec<Value> = {
            let mut jobs = lock(&self.jobs);
            let mut dirty = false;
            let mut queue_pos = 0;
            let mut out = Vec::with_capacity(jobs.list.len());
            for job in jobs.list.iter_mut() {
                let view = self.job_view(job, &mut dirty);
                let group = group_of(&view.state);
                *counts.entry(group).or_default() += 1;
                let position = (job.status == "queued" || job.status == "held").then(|| {
                    queue_pos += 1;
                    queue_pos
                });
                let speed = view.download.as_ref().and_then(|d| d.log.as_ref()).and_then(|l| logs.get(l)).copied();
                let mut v = json!(view);
                v["group"] = json!(group);
                v["speed"] = json!(if group == "active" { speed } else { None });
                v["position"] = json!(position);
                v["path"] = json!(job.opts.get("path").or_else(|| self.opts.defaults.get("path")));
                v["output"] = json!(job.opts.get("output"));
                v["ended"] = json!(job.ended);
                out.push(v);
            }
            jobs.dirty |= dirty;
            out
        };
        let (series, total) = {
            let s = lock(&self.speed);
            let series: Vec<Value> = s.series.iter().map(|(t, v)| json!([t, v])).collect();
            (series, s.series.back().map_or(0, |p| p.1))
        };
        let downloads: Vec<Value> = self
            .watcher
            .iter()
            .flat_map(|w| w.snapshot())
            .map(|i| {
                json!({"url": i.url, "state": i.state, "saveas": i.saveas, "downloaded": i.downloaded,
                       "speed": logs.get(&i.log), "updated": i.updated})
            })
            .collect();
        let events = lock(&self.events);
        let fresh: Vec<&Event> = events.list.iter().filter(|e| e.seq > since).collect();
        let settings = lock(&self.settings);
        json!({
            "jobs": jobs, "counts": counts, "speed": total, "series": series, "downloads": downloads,
            "queue": {"paused": settings.queue_paused, "max_active": settings.max_active},
            "watcher": self.watcher.is_some(), "events": fresh, "seq": events.seq,
        })
    }

    fn action(&self, body: &Value) -> Response {
        let action = text(body, "action");
        let ids: HashSet<&str> =
            body.get("ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        if !["hold", "resume", "retry", "top", "up", "down", "bottom", "remove"].contains(&action) {
            return error(400, "unknown action");
        }
        let delete_files = body.get("delete_files").and_then(Value::as_bool).unwrap_or(false);
        let mut changed = 0;
        let mut files = Vec::new();
        let mut problems: Vec<String> = Vec::new();
        {
            let mut guard = lock(&self.jobs);
            let jobs = &mut *guard;
            let waiting = |j: &Job| j.status == "queued" || j.status == "held";
            let selected: Vec<String> =
                jobs.list.iter().filter(|j| ids.contains(j.id.as_str())).map(|j| j.id.clone()).collect();
            match action {
                "hold" | "resume" => {
                    let (from, to) = if action == "hold" { ("queued", "held") } else { ("held", "queued") };
                    for j in jobs.list.iter_mut().filter(|j| ids.contains(j.id.as_str()) && j.status == from) {
                        j.status = to.into();
                        changed += 1;
                    }
                }
                "retry" => {
                    let mut dirty = false;
                    for id in &selected {
                        let Some(i) = jobs.list.iter().position(|j| &j.id == id) else { continue };
                        let state = self.job_view(&mut jobs.list[i], &mut dirty).state;
                        if !["failed", "interrupted", "lost", "removed", "error", "cancelled"].contains(&state.as_str())
                        {
                            continue;
                        }
                        if jobs.list[i].restored && jobs.list[i].secret {
                            problems
                                .push(format!("{}: credentials were not saved, add the link again", jobs.list[i].url));
                            continue;
                        }
                        let Some(mut j) = jobs.list.remove(i) else { continue };
                        j.status = "queued".into();
                        (j.error, j.started, j.last, j.ended) = (None, None, None, None);
                        (j.restored, j.notified) = (false, false);
                        jobs.list.push_back(j);
                        changed += 1;
                    }
                }
                "top" | "bottom" => {
                    let (mut picked, mut rest): (VecDeque<Job>, VecDeque<Job>) = std::mem::take(&mut jobs.list)
                        .into_iter()
                        .partition(|j| ids.contains(j.id.as_str()) && waiting(j));
                    changed = picked.len();
                    if action == "top" {
                        let at = rest.iter().position(waiting).unwrap_or(rest.len());
                        let tail = rest.split_off(at);
                        rest.append(&mut picked);
                        rest.extend(tail);
                    } else {
                        rest.append(&mut picked);
                    }
                    jobs.list = rest;
                }
                "up" | "down" => {
                    let slots: Vec<usize> = (0..jobs.list.len()).filter(|&i| waiting(&jobs.list[i])).collect();
                    let order: Vec<usize> = if action == "up" {
                        (1..slots.len()).collect()
                    } else {
                        (0..slots.len().saturating_sub(1)).rev().collect()
                    };
                    for k in order {
                        let other = if action == "up" { k - 1 } else { k + 1 };
                        let (a, b) = (slots[k], slots[other]);
                        if ids.contains(jobs.list[a].id.as_str()) && !ids.contains(jobs.list[b].id.as_str()) {
                            jobs.list.swap(a, b);
                            changed += 1;
                        }
                    }
                }
                _ => {
                    let mut dirty = false;
                    for id in &selected {
                        let Some(i) = jobs.list.iter().position(|j| &j.id == id) else { continue };
                        if jobs.list[i].status == "running" {
                            problems.push(format!("{}: being sent to IDM right now", jobs.list[i].url));
                            continue;
                        }
                        let view = self.job_view(&mut jobs.list[i], &mut dirty);
                        if delete_files && view.state == "complete" {
                            // Only a file IDM's own log named: a same-named file found on
                            // disk is good enough for a status, not for deleting.
                            match view.download.as_ref().filter(|d| d.log.is_some()).and_then(|d| d.saveas.clone()) {
                                Some(path) => files.push((path, jobs.list[i].started)),
                                None => problems.push(format!(
                                    "{}: IDM's log never named the file, left on disk",
                                    jobs.list[i].url
                                )),
                            }
                        }
                        jobs.list.remove(i);
                        changed += 1;
                    }
                }
            }
            jobs.dirty = true;
        }
        let deleted = delete_outputs(files, &mut problems);
        self.wake.notify_all();
        self.save();
        reply(200, json!({"changed": changed, "files_deleted": deleted, "problems": problems}))
    }

    fn purge(&self, body: &Value) -> Response {
        let groups: HashSet<&str> =
            body.get("groups").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        if groups.is_empty() || !groups.iter().all(|g| ["completed", "failed", "sent"].contains(g)) {
            return error(400, "groups must list completed, failed and/or sent");
        }
        let delete_files = body.get("delete_files").and_then(Value::as_bool).unwrap_or(false);
        let ids: Vec<String> = {
            let mut jobs = lock(&self.jobs);
            let mut dirty = false;
            let ids = jobs
                .list
                .iter_mut()
                .filter_map(|j| {
                    let state = self.job_view(j, &mut dirty).state;
                    groups.contains(group_of(&state)).then(|| j.id.clone())
                })
                .collect();
            jobs.dirty |= dirty;
            ids
        };
        self.action(&json!({"action": "remove", "ids": ids, "delete_files": delete_files}))
    }

    fn queue_control(&self, body: &Value) -> Response {
        {
            let mut s = lock(&self.settings);
            if let Some(p) = body.get("paused").and_then(Value::as_bool) {
                s.queue_paused = p;
            }
            if let Some(n) = body.get("max_active") {
                match n.as_u64().filter(|n| *n <= 100) {
                    Some(n) if n > 0 && self.watcher.is_none() => {
                        let _ = n;
                        return error(409, "a slot limit needs IDM log tracking, which is off");
                    }
                    Some(n) => s.max_active = n as usize,
                    None => return error(400, "max_active must be 0 to 100"),
                }
            }
        }
        self.wake.notify_all();
        match self.save_settings() {
            Ok(()) => reply(200, json!({"ok": true})),
            Err(e) => error(500, &e),
        }
    }

    /// Secrets are never returned, only whether they are set.
    fn settings_view(&self) -> Value {
        let n = lock(&self.settings).notify.clone();
        json!({
            "events": n.events, "ntfy_url": n.ntfy_url, "ntfy_topic": n.ntfy_topic, "gntp_host": n.gntp_host,
            "gntp_port": n.gntp_port, "telegram_chat": n.telegram_chat,
            "ntfy_token_set": !n.ntfy_token.is_empty(), "gntp_password_set": !n.gntp_password.is_empty(),
            "telegram_token_set": !n.telegram_token.is_empty(), "webhook_url_set": !n.webhook_url.is_empty(),
        })
    }

    /// Text fields: absent = keep. Secrets: absent or "" = keep, null = clear.
    fn update_settings(&self, body: &Value) -> Response {
        {
            let mut s = lock(&self.settings);
            let n = &mut s.notify;
            for (key, field) in [
                ("ntfy_url", &mut n.ntfy_url),
                ("ntfy_topic", &mut n.ntfy_topic),
                ("gntp_host", &mut n.gntp_host),
                ("telegram_chat", &mut n.telegram_chat),
            ] {
                if let Some(v) = body.get(key).and_then(Value::as_str) {
                    *field = v.trim().chars().take(500).collect();
                }
            }
            for (key, field) in [
                ("ntfy_token", &mut n.ntfy_token),
                ("gntp_password", &mut n.gntp_password),
                ("telegram_token", &mut n.telegram_token),
                ("webhook_url", &mut n.webhook_url),
            ] {
                match body.get(key) {
                    Some(Value::Null) => field.clear(),
                    Some(Value::String(v)) if !v.trim().is_empty() => *field = v.trim().chars().take(1000).collect(),
                    _ => {}
                }
            }
            if let Some(p) = body.get("gntp_port").and_then(Value::as_u64) {
                n.gntp_port = u16::try_from(p).unwrap_or(23053);
            }
            if let Some(list) = body.get("events").and_then(Value::as_array) {
                n.events = EVENTS.iter().filter(|e| list.iter().any(|v| v == *e)).map(|e| e.to_string()).collect();
            }
        }
        match self.save_settings() {
            Ok(()) => reply(200, self.settings_view()),
            Err(e) => error(500, &e),
        }
    }

    fn login(&self, body: &Value, peer: &str) -> Response {
        if self.sessions.throttled(peer) {
            return error(429, "too many failed logins, wait 5 minutes");
        }
        let password = text(body, "password");
        let hash = lock(&self.settings).password.clone();
        let ok = hash.is_some_and(|h| verify_password(password, &h))
            || self.opts.token.as_ref().is_some_and(|t| constant_time_eq(password.as_bytes(), t.as_bytes()));
        if !ok {
            self.sessions.failed(peer);
            return error(401, "wrong password");
        }
        self.sessions.succeeded(peer);
        self.signed_in()
    }

    fn signed_in(&self) -> Response {
        let Some(id) = self.sessions.create() else { return error(500, "no random source") };
        let mut r = reply(200, json!({"ok": true}));
        r.headers.push((
            "Set-Cookie",
            format!("{COOKIE}={id}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}", SESSION_IDLE.as_secs()),
        ));
        r
    }

    fn change_password(&self, head: &Head, body: &Value) -> Response {
        let current = lock(&self.settings).password.clone();
        if let Some(hash) = &current {
            if !verify_password(text(body, "current"), hash) {
                return error(403, "current password is wrong");
            }
        }
        let hash = match hash_password(text(body, "new")) {
            Ok(h) => h,
            Err(e) => return error(400, &e),
        };
        lock(&self.settings).password = Some(hash);
        if let Err(e) = self.save_settings() {
            lock(&self.settings).password = current;
            return error(500, &e);
        }
        match cookie(head).filter(|c| self.sessions.check(c)) {
            Some(mine) => {
                self.sessions.remove_others(mine);
                reply(200, json!({"ok": true}))
            }
            None => self.signed_in(),
        }
    }

    pub(super) fn panel(&self, head: &Head, path: &str, peer: &str, body: Value) -> Response {
        let authed = self.authorized(head);
        match (head.method.as_str(), path) {
            ("GET", "/api/session") => reply(
                200,
                json!({"authenticated": authed, "password_set": self.password_set(), "min_password": MIN_PASSWORD,
                       "version": env!("CARGO_PKG_VERSION")}),
            ),
            ("POST", "/api/login") => self.login(&body, peer),
            _ if !authed => error(401, "unauthorized"),
            ("POST", "/api/logout") => {
                if let Some(c) = cookie(head) {
                    self.sessions.remove(c);
                }
                let mut r = reply(200, json!({"ok": true}));
                r.headers.push(("Set-Cookie", format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")));
                r
            }
            ("GET", "/api/state") => {
                let since = head.target.split_once("since=").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
                reply(200, self.snapshot(since))
            }
            ("POST", "/api/add") => match parse_payload(&body, false) {
                Err(e) => error(400, &e),
                Ok((urls, opts)) => self.accept(urls, opts),
            },
            ("POST", "/api/action") => self.action(&body),
            ("POST", "/api/purge") => self.purge(&body),
            ("POST", "/api/queue") => self.queue_control(&body),
            ("POST", "/api/password") => self.change_password(head, &body),
            ("GET", "/api/settings") => reply(200, self.settings_view()),
            ("POST", "/api/settings") => self.update_settings(&body),
            ("POST", "/api/notify/test") => {
                let cfg = lock(&self.settings).notify.clone();
                let results: Vec<Value> = notify::send(&cfg, "test", "idmrs test", "Notifications work.")
                    .into_iter()
                    .map(|(c, r)| json!({"channel": c, "error": r.err()}))
                    .collect();
                reply(200, json!({"results": results}))
            }
            _ => error(404, "not found"),
        }
    }
}

fn group_of(state: &str) -> &'static str {
    match state {
        "queued" | "held" => "queued",
        "complete" => "completed",
        "failed" | "error" | "cancelled" | "removed" | "interrupted" | "lost" => "failed",
        "sent" | "added" => "sent",
        _ => "active",
    }
}

/// Delete finished files. Only regular files written after the job was sent.
fn delete_outputs(files: Vec<(String, Option<f64>)>, problems: &mut Vec<String>) -> usize {
    let mut deleted = 0;
    for (path, started) in files {
        let fresh = std::fs::symlink_metadata(&path).ok().is_some_and(|m| {
            let written = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            m.is_file() && written.zip(started).is_some_and(|(w, s)| w.as_secs_f64() >= s - 5.0)
        });
        if !fresh {
            problems.push(format!("{path}: missing or not written by this download, left alone"));
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => deleted += 1,
            Err(e) => problems.push(format!("{path}: {e}")),
        }
    }
    deleted
}
