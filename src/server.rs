// File        : idmrs/src/server.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : Agent server (port of idm/server.py): receives links over
//               HTTP/JSON and forwards them to IDM from ONE worker thread.
//               The HTTP API and jobs.json format are compatible with pyidm.

mod auth;
mod panel;

pub use panel::set_panel_password;

use crate::http::{read_head, Head, Response};
use crate::watcher::{lock, now, output_exists, percent_decode, LogWatcher};
use crate::{DownloadMode, SendLinkRequest};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::io::{self, BufReader, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8899;
const MAX_BODY: u64 = 1024 * 1024;
const MAX_URLS: usize = 500;
/// Links waiting in the agent queue (queued or held).
const MAX_WAITING: usize = 5000;
/// A sent job without any IDM activity for this long no longer occupies a slot.
const SLOT_GRACE: f64 = 60.0;
const MAX_CONNECTIONS: usize = 256;
const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "::1"];
/// Only these request options are written to disk: never passwords, cookies,
/// post data or user names.
const PERSIST_OPTS: [&str; 3] = ["path", "output", "add_only"];
/// (JSON field, type) in the order pyidm validates them.
const FIELDS: [(&str, Kind); 10] = [
    ("path", Kind::Str),
    ("output", Kind::Str),
    ("referrer", Kind::Str),
    ("cookie", Kind::StrOrObject),
    ("post_data", Kind::StrOrObject),
    ("username", Kind::Str),
    ("password", Kind::Str),
    ("confirm", Kind::Bool),
    ("user_agent", Kind::Str),
    ("add_only", Kind::Bool),
];

#[derive(Clone, Copy)]
enum Kind {
    Str,
    StrOrObject,
    Bool,
}

/// Whatever hands a link to the download manager ([`crate::IdmDownloader`]).
pub trait Downloader: Send + Sync + 'static {
    fn download(&self, req: &SendLinkRequest) -> Result<(), String>;
}

/// `%APPDATA%\idmrs\jobs.json` on Windows, `~/.idmrs/jobs.json` elsewhere.
pub fn default_jobs_file() -> PathBuf {
    let var = |n: &str| std::env::var_os(n).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        if let Some(appdata) = var("APPDATA") {
            return appdata.join("idmrs").join("jobs.json");
        }
    }
    var(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".idmrs")
        .join("jobs.json")
}

/// What IDM did with a download, as far as the log files / disk show.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Download {
    pub state: String,
    #[serde(default)]
    pub speed: Option<u64>,
    #[serde(default)]
    pub downloaded: Option<u64>,
    #[serde(default)]
    pub saveas: Option<String>,
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub updated: f64,
}

/// `GET /jobs/<id>`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobView {
    pub id: String,
    pub url: Option<String>,
    pub status: String,
    pub state: String,
    pub error: Option<String>,
    pub time: Option<f64>,
    pub download: Option<Download>,
}

#[derive(Debug, Clone, Serialize)]
struct Job {
    id: String,
    url: String,
    status: String,
    error: Option<String>,
    time: f64,
    started: Option<f64>,
    #[serde(rename = "final")]
    last: Option<Download>,
    ended: Option<f64>,
    opts: Map<String, Value>,
    /// The request carried credentials/cookies, which are never written to disk.
    #[serde(default)]
    secret: bool,
    #[serde(default)]
    notified: bool,
    #[serde(skip)]
    restored: bool,
}

pub struct ServerOptions {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    /// Used when a request does not set the field (`path`, `confirm`, `user_agent`, ...).
    pub defaults: Map<String, Value>,
    pub history: usize,
    pub verbose: bool,
    pub webui: bool,
    /// Seconds a finished job stays listed (0 = until removed).
    pub job_ttl: u64,
    /// None = keep jobs in memory only.
    pub jobs_file: Option<PathBuf>,
    /// Web panel password, queue and notification settings. None = memory only.
    pub settings_file: Option<PathBuf>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.into(),
            port: DEFAULT_PORT,
            token: None,
            defaults: Map::new(),
            history: 200,
            verbose: false,
            webui: true,
            job_ttl: 3600,
            jobs_file: None,
            settings_file: None,
        }
    }
}

#[derive(Default)]
struct Jobs {
    list: VecDeque<Job>, // oldest first; also the order of the queue
    dirty: bool,
}

struct State {
    opts: ServerOptions,
    watcher: Option<LogWatcher>,
    jobs: Mutex<Jobs>,
    save_lock: Mutex<()>,
    wake: Condvar,
    settings: Mutex<panel::PanelSettings>,
    sessions: auth::Sessions,
    events: Mutex<panel::Events>,
    speed: Mutex<panel::Speed>,
    outbox: Sender<(&'static str, String, String)>,
    connections: AtomicUsize,
    stopping: AtomicBool,
    started_at: f64,
}

/// Validate a request body. Returns (urls, opts) or the error message.
fn parse_payload(data: &Value, force_add: bool) -> Result<(Vec<String>, Map<String, Value>), String> {
    let data = data.as_object().ok_or("body must be a JSON object")?;
    let mut raw: Vec<&Value> = data.get("url").filter(|v| !v.is_null()).into_iter().collect();
    match data.get("urls") {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) => raw.extend(a),
        Some(_) => return Err("\"urls\" must be a list".into()),
    }
    if raw.is_empty() {
        return Err("no \"url\" or \"urls\" given".into());
    }
    if raw.len() > MAX_URLS {
        return Err(format!("too many urls (max {MAX_URLS})"));
    }
    let (mut urls, mut invalid) = (Vec::new(), Vec::new());
    for item in raw {
        match item.as_str().and_then(clean_url) {
            Some(u) => urls.push(u),
            None => {
                let s = item.as_str().map_or_else(|| item.to_string(), str::to_string);
                invalid.push(s.chars().take(200).collect::<String>());
            }
        }
    }
    if !invalid.is_empty() {
        invalid.truncate(5);
        return Err(format!("invalid url (only http/https/ftp): {}", invalid.join(", ")));
    }
    let mut opts = Map::new();
    for (key, kind) in FIELDS {
        let Some(v) = data.get(key) else { continue };
        if v.is_null() || v.as_str() == Some("") {
            continue;
        }
        match kind {
            Kind::Str if !v.is_string() => return Err(format!("\"{key}\" must be a string")),
            Kind::StrOrObject if !(v.is_string() || v.is_object()) => {
                return Err(format!("\"{key}\" must be a string or object"))
            }
            Kind::Bool if !v.is_boolean() => return Err(format!("\"{key}\" must be true/false")),
            _ => {}
        }
        opts.insert(key.into(), v.clone());
    }
    if force_add {
        opts.insert("add_only".into(), Value::Bool(true));
    }
    Ok((urls, opts))
}

fn clean_url(value: &str) -> Option<String> {
    let value = value.trim();
    let (scheme, rest) = value.split_once("://")?;
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
    let allowed = ["http", "https", "ftp"].iter().any(|s| scheme.eq_ignore_ascii_case(s));
    (allowed && !netloc.is_empty() && !value.contains('\0')).then(|| value.to_string())
}

/// `{"a": "1", "b": "2"}` joined as `a=1<sep>b=2`; a string is passed as is.
fn flatten(v: Option<&Value>, sep: &str) -> Option<String> {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    };
    match v? {
        Value::Object(m) => Some(m.iter().map(|(k, v)| format!("{k}={}", text(v))).collect::<Vec<_>>().join(sep)),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn request_for(url: &str, m: &Map<String, Value>) -> SendLinkRequest {
    let s = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
    let b = |k: &str| m.get(k).and_then(Value::as_bool).unwrap_or(false);
    SendLinkRequest {
        link: url.to_string(),
        referrer: s("referrer"),
        cookie: flatten(m.get("cookie"), "; "),
        post_data: flatten(m.get("post_data"), "\n"),
        user: s("username"),
        password: s("password"),
        path_to_save: s("path"),
        output: s("output"),
        user_agent: s("user_agent"),
        mode: DownloadMode::from_flags(b("confirm"), b("add_only")),
    }
}

/// Atomic replace (temp file + rename), readable by the owner only on Unix.
fn write_private(file: &std::path::Path, data: &[u8]) -> io::Result<()> {
    let mut tmp = file.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    io::Write::write_all(&mut o.open(&tmp)?, data)?;
    std::fs::rename(&tmp, file)
}

fn new_id() -> String {
    let mut bytes = [0u8; 6];
    if getrandom::getrandom(&mut bytes).is_err() {
        let t = now().to_bits().to_le_bytes();
        bytes.copy_from_slice(&t[..6]);
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn url_file_name(url: &str) -> String {
    let path = url.split_once("://").map_or(url, |(_, r)| r.find('/').map_or("", |i| &r[i..]));
    let path = percent_decode(path.split(['?', '#']).next().unwrap_or(""));
    path.rsplit(['/', '\\']).next().unwrap_or("").to_string()
}

impl State {
    fn submit(&self, urls: Vec<String>, opts: Map<String, Value>) -> Result<Vec<String>, String> {
        let mut ids = Vec::new();
        let secret = opts.keys().any(|k| !PERSIST_OPTS.contains(&k.as_str()) && k != "confirm" && k != "user_agent");
        {
            let mut jobs = lock(&self.jobs);
            let waiting = |j: &Job| j.status == "queued" || j.status == "held";
            if jobs.list.iter().filter(|j| waiting(j)).count() + urls.len() > MAX_WAITING {
                return Err(format!("queue is full (max {MAX_WAITING} waiting links)"));
            }
            for url in urls {
                let id = new_id();
                jobs.list.push_back(Job {
                    id: id.clone(),
                    url,
                    status: "queued".into(),
                    error: None,
                    time: now(),
                    started: None,
                    last: None,
                    ended: None,
                    opts: opts.clone(),
                    secret,
                    notified: false,
                    restored: false,
                });
                ids.push(id);
            }
            // Links not yet sent are never trimmed away.
            while jobs.list.len() > self.opts.history {
                let Some(i) = jobs.list.iter().position(|j| !waiting(j) && j.status != "running") else { break };
                jobs.list.remove(i);
            }
            jobs.dirty = true;
        }
        self.expire();
        self.save();
        self.wake.notify_all();
        Ok(ids)
    }

    fn accept(&self, urls: Vec<String>, opts: Map<String, Value>) -> Response {
        match self.submit(urls, opts) {
            Ok(ids) => reply(202, json!({"queued": ids.len(), "jobs": ids})),
            Err(e) => reply(503, json!({"error": e})),
        }
    }

    /// Drop finished jobs older than job_ttl.
    fn expire(&self) {
        if self.opts.job_ttl == 0 {
            return;
        }
        let (now, ttl) = (now(), self.opts.job_ttl as f64);
        let mut jobs = lock(&self.jobs);
        let before = jobs.list.len();
        jobs.list.retain(|j| j.ended.is_none_or(|e| now - e <= ttl));
        if jobs.list.len() != before {
            jobs.dirty = true;
        }
    }

    /// Write the job list atomically (temp file + rename). Never fails the caller.
    fn save(&self) {
        let Some(file) = &self.opts.jobs_file else { return };
        let _guard = lock(&self.save_lock);
        let data = {
            let mut jobs = lock(&self.jobs);
            jobs.dirty = false;
            let list: Vec<Job> = jobs
                .list
                .iter()
                .cloned()
                .map(|mut j| {
                    j.opts.retain(|k, _| PERSIST_OPTS.contains(&k.as_str()));
                    j
                })
                .collect();
            json!({"version": 1, "saved": now(), "jobs": list})
        };
        let written = write_private(file, data.to_string().as_bytes());
        if let Err(e) = written {
            lock(&self.jobs).dirty = true;
            if self.opts.verbose {
                eprintln!("cannot save {}: {e}", file.display());
            }
        }
    }

    /// `status` = result of handing the link to IDM; `state` = what IDM does with it.
    fn job_view(&self, job: &mut Job, dirty: &mut bool) -> JobView {
        let mut download = job.last.clone();
        if download.is_none() && job.status == "done" {
            if let (Some(w), Some(started)) = (&self.watcher, job.started) {
                if let Some(f) = w.find(&job.url, Some(started)) {
                    let d = Download {
                        state: f.state,
                        speed: f.speed,
                        downloaded: f.downloaded,
                        saveas: f.saveas,
                        log: Some(f.log),
                        updated: f.updated,
                    };
                    if d.state == "complete" || d.state == "removed" {
                        job.last = Some(d.clone());
                        job.ended = Some(now());
                        *dirty = true;
                    }
                    download = Some(d);
                }
            }
        }
        let add_only = job
            .opts
            .get("add_only")
            .or_else(|| self.opts.defaults.get("add_only"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // Tiny downloads: IDM may create and delete its log between two polls.
        if download.is_none() && job.status == "done" && !add_only && job.started.is_some_and(|s| now() - s > 3.0) {
            if let Some((saveas, size)) = self.probe_output(job) {
                let d = Download {
                    state: "complete".into(),
                    speed: None,
                    downloaded: size,
                    saveas: Some(saveas),
                    log: None,
                    updated: now(),
                };
                job.last = Some(d.clone());
                job.ended = Some(now());
                *dirty = true;
                download = Some(d);
            }
        }
        if self.watcher.is_none() && job.status == "done" && job.ended.is_none() {
            job.ended = Some(now()); // nothing will ever resolve it: let it expire
            *dirty = true;
        }
        let state = match job.status.as_str() {
            "interrupted" => "interrupted".into(),
            "failed" => "failed".into(),
            "queued" => "queued".into(),
            "held" => "held".into(),
            "running" => "sending".into(),
            _ => match &download {
                Some(d) if d.state != "unknown" => d.state.clone(),
                _ if add_only => "added".into(),
                _ => "sent".into(),
            },
        };
        JobView {
            id: job.id.clone(),
            url: Some(job.url.clone()),
            status: job.status.clone(),
            state,
            error: job.error.clone(),
            time: Some(job.time),
            download,
        }
    }

    fn probe_output(&self, job: &Job) -> Option<(String, Option<u64>)> {
        let text = |k: &str| job.opts.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let folder = text("path")
            .or_else(|| self.opts.defaults.get("path").and_then(Value::as_str).map(str::to_string))
            .filter(|s| !s.is_empty())?;
        let name = text("output").unwrap_or_else(|| url_file_name(&job.url));
        if name.is_empty() {
            return None;
        }
        let target = PathBuf::from(folder).join(name);
        let target_str = target.to_string_lossy().into_owned();
        output_exists(&target_str, job.started?).then(|| (target_str, std::fs::metadata(&target).ok().map(|m| m.len())))
    }

    /// Remember final states while IDM's log is still readable and expire old jobs.
    fn sweep(&self) {
        if let Some(w) = &self.watcher {
            let active = w.snapshot().into_iter().filter(|s| !s.gone && !s.complete && !s.cancelled);
            lock(&self.speed).sample(active.filter_map(|s| Some((s.log, s.downloaded?))));
        }
        let mut happened = Vec::new();
        {
            let mut jobs = lock(&self.jobs);
            let mut dirty = false;
            for job in jobs.list.iter_mut().filter(|j| j.status == "done" && j.last.is_none()) {
                let before = job.ended;
                let view = self.job_view(job, &mut dirty);
                if job.last.is_none()
                    && job.ended == before
                    && job.restored
                    && view.download.is_none()
                    && job.ended.is_none()
                    && now() - self.started_at > 60.0
                {
                    job.last = Some(Download {
                        state: "lost".into(),
                        speed: None,
                        downloaded: None,
                        saveas: None,
                        log: None,
                        updated: now(),
                    });
                    job.ended = Some(now());
                    dirty = true;
                }
            }
            for job in jobs.list.iter_mut().filter(|j| !j.notified) {
                let view = self.job_view(job, &mut dirty);
                let quiet = view.download.as_ref().is_none_or(|d| now() - d.updated >= 10.0);
                let kind = match view.state.as_str() {
                    "complete" => "completed",
                    "failed" => "failed",
                    "error" | "cancelled" if quiet => "failed",
                    "removed" => "removed",
                    _ => continue,
                };
                job.notified = true;
                dirty = true;
                happened.push((kind, job.url.clone(), job.error.clone().unwrap_or_default()));
            }
            jobs.dirty |= dirty;
        }
        for (kind, url, detail) in happened {
            self.emit(kind, &url, &detail);
        }
        self.expire();
        let dirty = lock(&self.jobs).dirty;
        if dirty {
            self.save();
        }
    }

    /// Jobs IDM is (probably) still working on; they occupy queue slots.
    fn active(&self, jobs: &mut Jobs) -> usize {
        let mut dirty = false;
        let mut count = 0;
        for job in jobs.list.iter_mut() {
            if job.status == "running" {
                count += 1;
            } else if job.status == "done" && job.ended.is_none() {
                let view = self.job_view(job, &mut dirty);
                let fresh = job.started.is_some_and(|s| now() - s < SLOT_GRACE);
                count += usize::from(match view.state.as_str() {
                    "sent" => fresh,
                    "error" | "cancelled" => view.download.is_some_and(|d| now() - d.updated < 10.0),
                    "complete" | "removed" | "added" => false,
                    _ => true,
                });
            }
        }
        jobs.dirty |= dirty;
        count
    }

    /// Block until a queued job may be sent. None = shutting down.
    fn next_job(&self) -> Option<(String, String, Map<String, Value>)> {
        let mut jobs = lock(&self.jobs);
        loop {
            let (paused, max) = {
                let s = lock(&self.settings);
                (s.queue_paused, s.max_active)
            };
            if !paused && (max == 0 || self.watcher.is_none() || self.active(&mut jobs) < max) {
                if let Some(job) = jobs.list.iter_mut().find(|j| j.status == "queued") {
                    job.status = "running".into();
                    job.started = Some(now());
                    let task = (job.id.clone(), job.url.clone(), job.opts.clone());
                    jobs.dirty = true;
                    return Some(task);
                }
            }
            if self.stopping.load(Ordering::SeqCst) {
                return None;
            }
            jobs = self.wake.wait_timeout(jobs, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// The only thread that talks to IDM (COM is thread-affine).
    fn work(&self, downloader: Arc<dyn Downloader>) {
        while let Some((id, url, opts)) = self.next_job() {
            // Persist "running" first: whatever is still "queued" on disk was never sent.
            self.save();
            let mut merged = self.opts.defaults.clone();
            merged.extend(opts);
            let req = request_for(&url, &merged);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| downloader.download(&req)))
                .unwrap_or_else(|_| Err("downloader panicked".into()));
            let status = if result.is_ok() { "done" } else { "failed" };
            {
                let mut jobs = lock(&self.jobs);
                if let Some(job) = jobs.list.iter_mut().find(|j| j.id == id) {
                    job.status = status.into();
                    job.error = result.err();
                    if status == "failed" {
                        job.ended = Some(now());
                    }
                    jobs.dirty = true;
                }
            }
            if self.opts.verbose {
                eprintln!("[job {id}] {status} {url}");
            }
        }
    }

    /// API token, browser session, or (only when neither a token nor a panel
    /// password exists) a same-origin loopback request.
    fn authorized(&self, head: &Head) -> bool {
        if self.session_ok(head) {
            return true;
        }
        if let Some(token) = &self.opts.token {
            let mut got = head.header("X-Token").unwrap_or("");
            if let Some(auth) = head.header("Authorization") {
                if auth.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("bearer ")) {
                    got = auth[7..].trim();
                }
            }
            return constant_time_eq(got.as_bytes(), token.as_bytes());
        }
        !self.password_set() && loopback_request(head)
    }

    fn health(&self) -> Value {
        json!({
            "status": "ok",
            "version": env!("CARGO_PKG_VERSION"),
            "pending": lock(&self.jobs).list.iter().filter(|j| j.status == "queued").count(),
            "watcher": self.watcher.as_ref().is_some_and(LogWatcher::available),
        })
    }

    fn route(&self, head: &Head, peer: &str, body: &mut dyn Read, consumed: &mut bool) -> Response {
        let path = head.path().trim_end_matches('/');
        let not_found = || reply(404, json!({"error": "not found"}));
        let unauthorized = || reply(401, json!({"error": "unauthorized"}));
        if self.opts.webui && path.starts_with("/api/") {
            let mut data = Value::Null;
            if head.method == "POST" {
                // Refuse before reading a body from a stranger, except the login itself.
                if path != "/api/login" && !self.authorized(head) {
                    return unauthorized();
                }
                data = match read_json(head, body, consumed) {
                    Ok(v) => v,
                    Err(r) => return r,
                };
            }
            return self.panel(head, path, peer, data);
        }
        match head.method.as_str() {
            "GET" => {
                if self.opts.webui {
                    match path {
                        "" | "/ui" => return asset("text/html; charset=utf-8", include_str!("webui/index.html")),
                        "/app.js" => return asset("text/javascript; charset=utf-8", include_str!("webui/app.js")),
                        "/app.css" => return asset("text/css; charset=utf-8", include_str!("webui/app.css")),
                        _ => {}
                    }
                }
                if path == "/health" {
                    return reply(200, self.health());
                }
                if !self.authorized(head) {
                    return unauthorized();
                }
                if path == "/downloads" {
                    let items: Vec<Value> = self
                        .watcher
                        .iter()
                        .flat_map(|w| w.snapshot())
                        .map(|i| {
                            json!({"url": i.url, "state": i.state, "speed": i.speed, "downloaded": i.downloaded,
                                   "saveas": i.saveas, "log": i.log, "updated": i.updated})
                        })
                        .collect();
                    return reply(200, json!({"watcher": self.watcher.is_some(), "downloads": items}));
                }
                if path == "/jobs" {
                    let views: Vec<JobView> = {
                        let mut jobs = lock(&self.jobs);
                        let mut dirty = false;
                        let v = jobs.list.iter_mut().rev().map(|j| self.job_view(j, &mut dirty)).collect();
                        jobs.dirty |= dirty;
                        v
                    };
                    self.expire();
                    return reply(200, json!({"jobs": views}));
                }
                if let Some(id) = path.strip_prefix("/jobs/") {
                    let mut jobs = lock(&self.jobs);
                    let mut dirty = false;
                    let view = jobs.list.iter_mut().find(|j| j.id == id).map(|j| self.job_view(j, &mut dirty));
                    jobs.dirty |= dirty;
                    return match view {
                        Some(v) => reply(200, json!(v)),
                        None => reply(404, json!({"error": "job not found"})),
                    };
                }
                not_found()
            }
            "DELETE" => {
                let Some(id) = path.strip_prefix("/jobs/") else { return not_found() };
                if !self.authorized(head) {
                    return unauthorized();
                }
                let removed = {
                    let mut jobs = lock(&self.jobs);
                    let before = jobs.list.len();
                    jobs.list.retain(|j| j.id != id);
                    jobs.list.len() != before
                };
                if !removed {
                    return reply(404, json!({"error": "job not found"}));
                }
                self.save();
                reply(200, json!({"removed": id}))
            }
            "POST" => {
                if !["/send", "/add", "/jobs/clear"].contains(&path) {
                    return not_found();
                }
                if !self.authorized(head) {
                    return unauthorized();
                }
                if path == "/jobs/clear" {
                    if !is_json(head) {
                        return reply(415, json!({"error": "Content-Type must be application/json"}));
                    }
                    // The body is ignored, but must be read for keep-alive to stay in sync.
                    let length = head.header("Content-Length").and_then(|v| v.trim().parse::<u64>().ok());
                    if let Some(n) = length.filter(|n| *n <= MAX_BODY && head.header("Transfer-Encoding").is_none()) {
                        *consumed = io::copy(&mut body.take(n), &mut io::sink()).ok() == Some(n);
                    }
                    let cleared = {
                        let mut jobs = lock(&self.jobs);
                        let before = jobs.list.len();
                        jobs.list.retain(|j| j.ended.is_none());
                        before - jobs.list.len()
                    };
                    self.save();
                    return reply(200, json!({"cleared": cleared}));
                }
                match read_json(head, body, consumed)
                    .and_then(|v| parse_payload(&v, path == "/add").map_err(|e| reply(400, json!({"error": e}))))
                {
                    Err(r) => r,
                    Ok((urls, opts)) => self.accept(urls, opts),
                }
            }
            _ => reply(501, json!({"error": "unsupported method"})),
        }
    }

    fn handle(&self, mut stream: TcpStream) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        let peer = stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
        let mut reader = BufReader::new(stream.try_clone()?);
        while !self.stopping.load(Ordering::SeqCst) {
            let Some(head) = read_head(&mut reader)? else { break };
            if head.header("Expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
                io::Write::write_all(&mut stream, b"HTTP/1.1 100 Continue\r\n\r\n")?;
            }
            let mut consumed = false;
            let response = self.route(&head, &peer, &mut reader, &mut consumed);
            let unread = head.has_body() && !consumed;
            let keep = head.keep_alive() && !unread;
            response.write(&mut stream, keep)?;
            if self.opts.verbose {
                eprintln!("{peer} - \"{} {} {}\" {} -", head.method, head.target, head.version, response.code);
            }
            if !keep {
                if unread {
                    // Closing with unread input resets the connection on Windows.
                    let _ = stream.shutdown(Shutdown::Write);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let _ = io::copy(&mut (&mut reader).take(2 * MAX_BODY), &mut io::sink());
                }
                break;
            }
        }
        Ok(())
    }
}

/// Block DNS rebinding (Host) and cross-site pages (Origin).
fn loopback_request(head: &Head) -> bool {
    let host = head.header("Host").unwrap_or("").to_ascii_lowercase();
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host.as_str(), |(h, _)| h),
    };
    same_origin(head) && LOOPBACK.contains(&name)
}

fn same_origin(head: &Head) -> bool {
    let host = head.header("Host").unwrap_or("");
    head.header("Origin").filter(|o| !o.is_empty()).is_none_or(|origin| {
        let netloc = origin.split_once("://").map_or("", |(_, r)| r.split('/').next().unwrap_or(""));
        netloc.eq_ignore_ascii_case(host)
    })
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    Response { code: 200, content_type, body: body.into(), html: true, headers: Vec::new() }
}

fn is_json(head: &Head) -> bool {
    let ctype = head.header("Content-Type").unwrap_or("");
    ctype.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json")
}

fn read_json(head: &Head, body: &mut dyn Read, consumed: &mut bool) -> Result<Value, Response> {
    let fail = |code: u16, msg: &str| reply(code, json!({"error": msg}));
    if !is_json(head) {
        return Err(fail(415, "Content-Type must be application/json"));
    }
    let length = match head.header("Content-Length").map_or(Ok(0i64), |v| v.trim().parse::<i64>()) {
        Err(_) => return Err(fail(400, "bad Content-Length")),
        Ok(n) if n <= 0 => return Err(fail(411, "Content-Length required")),
        Ok(n) if n as u64 > MAX_BODY => return Err(fail(413, "body too large")),
        Ok(n) => n as usize,
    };
    let mut data = vec![0u8; length];
    body.read_exact(&mut data).map_err(|e| fail(400, &e.to_string()))?;
    *consumed = true;
    serde_json::from_slice(&data).map_err(|e| fail(400, &e.to_string()))
}

fn reply(code: u16, value: Value) -> Response {
    Response {
        code,
        content_type: "application/json; charset=utf-8",
        body: value.to_string().into_bytes(),
        html: false,
        headers: Vec::new(),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && std::hint::black_box(a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y))) == 0
}

/// Load a saved job list. An unreadable file is renamed to `*.bad`.
fn load_jobs(file: &PathBuf, history: usize) -> VecDeque<Job> {
    let text = match std::fs::read(file) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return VecDeque::new(),
        Err(_) => Vec::new(),
    };
    let parsed: Option<Value> = serde_json::from_slice(&text).ok();
    let Some(items) = parsed.as_ref().and_then(|v| v.get("jobs")).and_then(Value::as_array) else {
        let mut bad = file.clone().into_os_string();
        bad.push(".bad");
        let _ = std::fs::rename(file, bad);
        return VecDeque::new();
    };
    let t = now();
    items[items.len().saturating_sub(history)..]
        .iter()
        .filter_map(|it| {
            let text = |k: &str| it.get(k).and_then(Value::as_str).map(str::to_string);
            let num = |k: &str| it.get(k).and_then(Value::as_f64);
            let mut job = Job {
                id: text("id")?,
                url: text("url")?,
                status: text("status").unwrap_or_else(|| "done".into()),
                error: text("error"),
                time: num("time").unwrap_or(t),
                started: num("started"),
                last: it.get("final").and_then(|v| serde_json::from_value(v.clone()).ok()),
                ended: num("ended"),
                opts: it.get("opts").and_then(Value::as_object).cloned().unwrap_or_default(),
                secret: it.get("secret").and_then(Value::as_bool).unwrap_or(false),
                notified: false,
                restored: true,
            };
            // Never sent and complete on disk: safe to keep waiting. pyidm files
            // have no "secret" field, so their queued jobs stay conservative.
            let never_sent = (job.status == "queued" || job.status == "held")
                && it.get("secret").and_then(Value::as_bool) == Some(false);
            if !never_sent && ["queued", "held", "running"].contains(&job.status.as_str()) {
                // Never resend automatically: it could download twice.
                job.status = "interrupted".into();
                job.error =
                    Some("agent stopped before the link was confirmed sent; check IDM, resend if needed".into());
                job.ended = Some(t);
            }
            job.notified = job.ended.is_some();
            Some(job)
        })
        .collect()
}

pub struct AgentServer {
    opts: ServerOptions,
    watcher: Option<LogWatcher>,
    downloader: Arc<dyn Downloader>,
}

/// A listening server. Dropping it (or calling [`RunningServer::stop`]) shuts it down.
pub struct RunningServer {
    addr: SocketAddr,
    state: Arc<State>,
    done: Receiver<()>,
    stop_sweeper: Option<Sender<()>>,
}

impl AgentServer {
    pub fn new(
        downloader: Arc<dyn Downloader>,
        mut opts: ServerOptions,
        watcher: Option<LogWatcher>,
    ) -> anyhow::Result<Self> {
        opts.token = opts.token.filter(|t| !t.is_empty());
        if !LOOPBACK.contains(&opts.host.as_str()) && opts.token.is_none() {
            anyhow::bail!("Refusing to listen on {} without a token (use --token or PYIDM_TOKEN)", opts.host);
        }
        opts.defaults.retain(|_, v| !v.is_null() && v.as_str() != Some(""));
        Ok(Self { opts, watcher, downloader })
    }

    /// Bind, restore saved jobs and start all threads.
    pub fn start(self) -> anyhow::Result<RunningServer> {
        let want_v6 = self.opts.host.contains(':');
        let addrs: Vec<SocketAddr> = (self.opts.host.as_str(), self.opts.port).to_socket_addrs()?.collect();
        let addr = addrs
            .iter()
            .find(|a| a.is_ipv6() == want_v6)
            .or(addrs.first())
            .ok_or_else(|| anyhow::anyhow!("cannot resolve {}", self.opts.host))?;
        let listener = TcpListener::bind(addr).map_err(|e| anyhow::anyhow!("cannot listen on {addr}: {e}"))?;
        let addr = listener.local_addr()?;

        let restored = match &self.opts.jobs_file {
            Some(f) => load_jobs(f, self.opts.history),
            None => VecDeque::new(),
        };
        let mut watcher = self.watcher;
        if let Some(w) = &watcher {
            // Logs of downloads running when the agent stopped must be re-read.
            let oldest = restored
                .iter()
                .filter(|j| j.status == "done" && j.last.is_none())
                .filter_map(|j| j.started)
                .reduce(f64::min);
            if let Some(t) = oldest {
                w.widen_recent((now() - t).floor() + 60.0);
            }
            if !w.start() {
                watcher = None;
            }
        }

        let settings = match &self.opts.settings_file {
            Some(f) => panel::PanelSettings::load(f)?,
            None => Default::default(),
        };
        let (outbox, inbox) = mpsc::channel();
        let state = Arc::new(State {
            opts: self.opts,
            watcher,
            jobs: Mutex::new(Jobs { list: restored, dirty: false }),
            save_lock: Mutex::new(()),
            wake: Condvar::new(),
            settings: Mutex::new(settings),
            sessions: Default::default(),
            events: Default::default(),
            speed: Default::default(),
            outbox,
            connections: AtomicUsize::new(0),
            stopping: AtomicBool::new(false),
            started_at: now(),
        });

        let s = state.clone();
        std::thread::Builder::new().name("idmrs-notify".into()).spawn(move || s.deliver(inbox))?;

        let (done_tx, done) = mpsc::channel();
        let (s, downloader) = (state.clone(), self.downloader);
        std::thread::Builder::new().name("idmrs-com".into()).spawn(move || {
            s.work(downloader);
            let _ = done_tx.send(());
        })?;

        let (stop_sweeper, stopped) = mpsc::channel::<()>();
        let s = state.clone();
        std::thread::Builder::new().name("idmrs-sweep".into()).spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(Duration::from_secs(1)) {
                s.sweep();
            }
        })?;

        let s = state.clone();
        std::thread::Builder::new().name("idmrs-http".into()).spawn(move || {
            for stream in listener.incoming() {
                if s.stopping.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                };
                if s.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    let _ = reply(503, json!({"error": "too many connections"})).write(&mut stream, false);
                    s.connections.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let conn = s.clone();
                let spawned = std::thread::Builder::new().spawn(move || {
                    // Peer resets and timeouts are normal; nothing to report.
                    let _ = conn.handle(stream);
                    conn.connections.fetch_sub(1, Ordering::SeqCst);
                });
                if spawned.is_err() {
                    s.connections.fetch_sub(1, Ordering::SeqCst);
                }
            }
        })?;

        Ok(RunningServer { addr, state, done, stop_sweeper: Some(stop_sweeper) })
    }
}

impl RunningServer {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Number of jobs loaded from the jobs file.
    pub fn restored(&self) -> usize {
        lock(&self.state.jobs).list.iter().filter(|j| j.restored).count()
    }

    pub fn watching(&self) -> bool {
        self.state.watcher.is_some()
    }

    /// Save, let the worker finish what is queued (max 5 s) and close the port.
    pub fn stop(&mut self) {
        if self.state.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop_sweeper.take();
        self.state.save();
        let mut wake = self.addr;
        if wake.ip().is_unspecified() {
            wake.set_ip(match wake.ip() {
                IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
            });
        }
        let _ = TcpStream::connect_timeout(&wake, Duration::from_secs(1));
        self.state.wake.notify_all();
        let _ = self.done.recv_timeout(Duration::from_secs(5));
        self.state.save();
        if let Some(w) = &self.state.watcher {
            w.stop();
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_validation() {
        let p = |v: Value| parse_payload(&v, false);
        assert_eq!(p(json!([])).unwrap_err(), "body must be a JSON object");
        assert_eq!(p(json!({})).unwrap_err(), "no \"url\" or \"urls\" given");
        assert_eq!(p(json!({"url": "file:///x"})).unwrap_err(), "invalid url (only http/https/ftp): file:///x");
        assert_eq!(p(json!({"url": "http://a", "confirm": 1})).unwrap_err(), "\"confirm\" must be true/false");
        let (urls, opts) = parse_payload(&json!({"urls": [" HTTP://a/x "], "path": ""}), true).unwrap();
        assert_eq!(urls, ["HTTP://a/x"]);
        assert_eq!(Value::Object(opts), json!({"add_only": true}));
    }

    #[test]
    fn dict_fields_keep_order() {
        let r = request_for(
            "http://a",
            json!({"cookie": {"b": "2", "a": 1}, "post_data": {"x": "y", "z": true}}).as_object().unwrap(),
        );
        assert_eq!(r.cookie.as_deref(), Some("b=2; a=1"));
        assert_eq!(r.post_data.as_deref(), Some("x=y\nz=True"));
    }

    #[test]
    fn file_name_from_url() {
        assert_eq!(url_file_name("http://h/a/b%20c.zip?x=1"), "b c.zip");
        assert_eq!(url_file_name("http://h"), "");
    }
}
