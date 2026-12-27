// File        : idmrs/src/watcher.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : Tracks IDM download state by tailing IDM's own log files in
//               %APPDATA%\IDM\DwnlData\<USERNAME> (port of idm/watcher.py).
//               COM only hands a link over, so the logs are the source of truth.

use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_ITEMS: usize = 500;
const KEEP_FINISHED: f64 = 600.0;

/// Seconds since the Unix epoch.
pub fn now() -> f64 {
    epoch(SystemTime::now())
}

fn epoch(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(unix)]
fn created_time(m: &fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    m.ctime() as f64
}

#[cfg(not(unix))]
fn created_time(m: &fs::Metadata) -> f64 {
    m.created().or_else(|_| m.modified()).map(epoch).unwrap_or(0.0)
}

/// State of one IDM log file.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub log: String,
    pub url: Option<String>,
    pub saveas: Option<String>,
    pub state: String,
    pub event: Option<&'static str>,
    pub time: Option<u64>,
    pub speed: Option<u64>,
    pub downloaded: Option<u64>,
    pub complete: bool,
    pub error: bool,
    pub cancelled: bool,
    pub retrying: bool,
    pub gone: bool,
    pub finished: Option<f64>,
    pub created: f64,
    pub updated: f64,
}

fn event_state(event: Option<&str>) -> &'static str {
    match event {
        Some("adding") => "added",
        Some("downloading") => "downloading",
        Some("download_complete" | "rebuilding_complete") => "complete",
        Some("rename" | "deleting" | "last_chunk") => "finishing",
        Some("connecting") => "connecting",
        Some("cancel") => "cancelled",
        _ => "unknown",
    }
}

/// `complete`/`failed`/... are final at once; `error`/`cancelled` only after
/// staying unchanged for `grace` seconds (IDM logs them during retries too).
pub fn is_final(state: &str, stable_for: f64, grace: f64) -> bool {
    match state {
        "complete" | "failed" | "removed" | "interrupted" | "lost" => true,
        "error" | "cancelled" => stable_for >= grace,
        _ => false,
    }
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn normalize_url(url: &str) -> String {
    let decoded = percent_decode(url.trim());
    decoded.split('#').next().unwrap_or("").trim_end_matches('/').to_lowercase()
}

/// `%APPDATA%\IDM\DwnlData\<USERNAME>`, or None when APPDATA/USERNAME is unknown.
pub fn default_log_dir() -> Option<PathBuf> {
    let var = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
    let appdata = var("APPDATA")?;
    let user = var("USERNAME").or_else(|| var("USER")).or_else(|| var("LOGNAME"))?;
    Some(Path::new(&appdata).join("IDM").join("DwnlData").join(user))
}

/// `Url ((?:https?|ftp)://\S+)`
fn match_url(line: &str) -> Option<&str> {
    line.match_indices("Url ").find_map(|(i, _)| {
        let rest = &line[i + 4..];
        let scheme = ["http://", "https://", "ftp://"].iter().find(|s| rest.starts_with(**s))?;
        let url = rest.split(char::is_whitespace).next()?;
        (url.len() > scheme.len()).then_some(url)
    })
}

/// `time (\d+), speed (\d+), downl (\d+)`
fn match_progress(line: &str) -> Option<(u64, u64, u64)> {
    fn number(s: &str) -> Option<(u64, &str)> {
        let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        Some((s[..end].parse().ok()?, &s[end..]))
    }
    line.match_indices("time ").find_map(|(i, _)| {
        let (t, rest) = number(&line[i + 5..])?;
        let (s, rest) = number(rest.strip_prefix(", speed ")?)?;
        let (d, _) = number(rest.strip_prefix(", downl ")?)?;
        Some((t, s, d))
    })
}

/// True if the file IDM was writing exists, is non-empty and was written after
/// `created`. Also accepts IDM's renamed copies (name_1.ext, name (1).ext).
pub(crate) fn output_exists(target: &str, created: f64) -> bool {
    let newer = created - 5.0;
    let ok = |p: &Path| {
        fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0 && m.modified().map(epoch).unwrap_or(0.0) >= newer)
    };
    let target = Path::new(target);
    if ok(target) {
        return true;
    }
    let (Some(stem), folder) = (target.file_stem(), target.parent()) else { return false };
    let folder = folder.filter(|f| !f.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let ext = |p: &Path| p.extension().map(|e| e.to_string_lossy().to_lowercase());
    let stem = stem.to_string_lossy();
    let Ok(entries) = fs::read_dir(folder) else { return false };
    entries.flatten().any(|e| {
        let p = e.path();
        ext(&p) == ext(target)
            && p.file_stem().is_some_and(|s| s.to_string_lossy().starts_with(stem.as_ref()))
            && ok(&p)
    })
}

#[derive(Default)]
struct Inner {
    items: HashMap<PathBuf, Status>,
    order: VecDeque<PathBuf>, // insertion order, for eviction
    lines: HashMap<PathBuf, VecDeque<String>>,
    pos: HashMap<PathBuf, u64>,
    history: HashSet<PathBuf>, // skipped at start, re-read once if they grow
}

impl Inner {
    fn drop_item(&mut self, path: &Path) {
        self.items.remove(path);
        self.order.retain(|p| p != path);
        self.lines.remove(path);
    }

    fn apply(&mut self, path: &Path, meta: &fs::Metadata, text: &str) {
        if !self.items.contains_key(path) {
            let status = Status {
                log: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                url: None,
                saveas: None,
                state: "unknown".into(),
                event: None,
                time: None,
                speed: None,
                downloaded: None,
                complete: false,
                error: false,
                cancelled: false,
                retrying: false,
                gone: false,
                finished: None,
                created: created_time(meta),
                updated: meta.modified().map(epoch).unwrap_or_else(|_| now()),
            };
            self.items.insert(path.to_path_buf(), status);
            self.order.push_back(path.to_path_buf());
            while self.items.len() > MAX_ITEMS {
                let Some(old) = self.order.pop_front() else { break };
                self.items.remove(&old);
                self.lines.remove(&old);
            }
        }
        let Some(s) = self.items.get_mut(path) else { return };
        let recent = self.lines.entry(path.to_path_buf()).or_default();
        let mut changed = false;
        for line in text.split(['\r', '\n']).map(str::trim).filter(|l| !l.is_empty()) {
            changed = true;
            if recent.len() == 20 {
                recent.pop_front();
            }
            recent.push_back(line.to_string());
            if let Some(url) = match_url(line) {
                s.url = Some(url.to_string());
            }
            if let Some((_, file)) = line.split_once("to file ") {
                s.saveas = Some(file.trim().to_string());
            }
            if line.contains("downl ") {
                if s.complete {
                    continue;
                }
                if let Some((t, sp, d)) = match_progress(line) {
                    (s.time, s.speed, s.downloaded) = (Some(t), Some(sp), Some(d));
                }
                s.cancelled = false;
                s.event = Some("downloading");
            } else if line.contains("Download complete.") {
                s.complete = true;
                s.event = Some("download_complete");
            } else if line.contains("Rebuilding complete") {
                s.complete = true;
                s.event = Some("rebuilding_complete");
            } else if line.contains("Rename temp file") {
                s.event = Some("rename");
            } else if line.contains("Deleting temp") {
                s.event = Some("deleting");
            } else if line.contains("Adding file ") {
                s.event = Some("adding");
                s.cancelled = false;
            } else if line.contains("Connecting...") {
                s.event = Some("connecting");
                s.cancelled = false;
            } else if line.contains("This is the last chunk. End rebuilding.") {
                s.event = Some("last_chunk");
            } else if line.contains("Cancel by user.") {
                s.cancelled = true;
                s.complete = false;
                s.event = Some("cancel");
            }
        }
        if !changed {
            return;
        }
        if s.complete {
            (s.error, s.retrying, s.cancelled) = (false, false, false);
        } else {
            s.error = recent.iter().any(|l| l.contains("This is the last chunk"));
            s.retrying = recent.iter().any(|l| l.contains("Connecting..."));
        }
        s.state = if s.complete {
            "complete"
        } else if s.cancelled {
            "cancelled"
        } else if s.error {
            "error"
        } else if s.retrying {
            "connecting"
        } else {
            event_state(s.event)
        }
        .to_string();
        s.updated = now();
    }

    /// Logs that disappeared: IDM deletes a log on completion and on job removal.
    fn reap(&mut self, now: f64, seen: &HashSet<PathBuf>) {
        let mut expired = Vec::new();
        for (path, s) in self.items.iter_mut() {
            if s.gone {
                if now - s.finished.unwrap_or(now) > KEEP_FINISHED {
                    expired.push(path.clone());
                }
                continue;
            }
            if seen.contains(path) {
                continue;
            }
            s.gone = true;
            s.finished = Some(now);
            s.updated = now;
            if s.complete || s.saveas.as_deref().is_some_and(|t| output_exists(t, s.created)) {
                s.complete = true;
                (s.error, s.retrying, s.cancelled) = (false, false, false);
                s.state = "complete".into();
            } else {
                s.state = "removed".into();
            }
            self.pos.remove(path);
            self.lines.remove(path);
            self.history.remove(path);
        }
        for path in expired {
            self.drop_item(&path);
        }
    }
}

fn walk(dir: &Path, depth: u8, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if depth < 16 {
                walk(&path, depth + 1, out);
            }
        } else if entry.file_name().to_string_lossy().ends_with(".log") {
            out.push(path);
        }
    }
}

struct Shared {
    dir: Option<PathBuf>,
    inner: Mutex<Inner>,
}

impl Shared {
    fn available(&self) -> bool {
        self.dir.as_deref().is_some_and(Path::is_dir)
    }

    fn scan(&self, initial: bool, recent: f64) {
        let Some(dir) = self.dir.as_deref().filter(|d| d.is_dir()) else { return };
        let now = now();
        let mut files = Vec::new();
        walk(dir, 0, &mut files);
        let mut seen = HashSet::new();
        for path in files {
            let Ok(meta) = fs::metadata(&path) else { continue };
            seen.insert(path.clone());
            let mtime = meta.modified().map(epoch).unwrap_or(now);
            let mut inner = lock(&self.inner);
            if inner.items.get(&path).is_some_and(|s| s.gone) {
                inner.drop_item(&path); // IDM reused the file name: start over
                inner.pos.remove(&path);
            }
            let size = meta.len();
            let mut pos = match inner.pos.get(&path).copied() {
                None if initial && now - mtime > recent => {
                    inner.pos.insert(path.clone(), size);
                    inner.history.insert(path);
                    continue;
                }
                None => 0,
                Some(p) if inner.history.contains(&path) && size > p => {
                    inner.history.remove(&path);
                    0
                }
                Some(p) => p,
            };
            if size < pos {
                pos = 0;
                inner.drop_item(&path);
            }
            if size == pos {
                inner.pos.insert(path, pos);
                continue;
            }
            let mut data = Vec::new();
            let read = fs::File::open(&path).and_then(|mut f| {
                f.seek(SeekFrom::Start(pos))?;
                f.read_to_end(&mut data)
            });
            if read.is_err() {
                continue;
            }
            // While the file is being written, keep a half line for the next pass.
            let len = if now - mtime >= 2.0 {
                data.len()
            } else {
                data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1)
            };
            if len == 0 {
                continue;
            }
            inner.pos.insert(path.clone(), pos + len as u64);
            let text = String::from_utf8_lossy(&data[..len]);
            inner.apply(&path, &meta, text.trim_start_matches('\u{feff}'));
        }
        lock(&self.inner).reap(now, &seen);
    }
}

/// Background thread that tails IDM log files.
pub struct LogWatcher {
    shared: Arc<Shared>,
    interval: Duration,
    recent: Mutex<f64>,
    thread: Mutex<Option<(Sender<()>, JoinHandle<()>)>>,
}

impl LogWatcher {
    /// `log_dir` None = [`default_log_dir`].
    pub fn new(log_dir: Option<PathBuf>, interval: f64) -> Self {
        let dir = log_dir.filter(|d| !d.as_os_str().is_empty()).or_else(default_log_dir);
        let interval = if interval.is_finite() { interval.clamp(0.05, 3600.0) } else { 0.5 };
        Self {
            shared: Arc::new(Shared { dir, inner: Mutex::default() }),
            interval: Duration::from_secs_f64(interval),
            recent: Mutex::new(300.0),
            thread: Mutex::new(None),
        }
    }

    pub fn log_dir(&self) -> Option<&Path> {
        self.shared.dir.as_deref()
    }

    pub fn available(&self) -> bool {
        self.shared.available()
    }

    /// Widen the start window: at start only logs touched within N seconds are parsed.
    pub fn widen_recent(&self, seconds: f64) {
        let mut r = lock(&self.recent);
        *r = r.max(seconds);
    }

    /// One pass over the log folder.
    pub fn scan(&self, initial: bool) {
        let recent = *lock(&self.recent);
        self.shared.scan(initial, recent);
    }

    pub fn start(&self) -> bool {
        if !self.available() {
            return false;
        }
        let mut thread = lock(&self.thread);
        if thread.is_some() {
            return true;
        }
        self.scan(true);
        let (stop, stopped) = mpsc::channel();
        let (shared, interval) = (self.shared.clone(), self.interval);
        let recent = *lock(&self.recent);
        let spawned = std::thread::Builder::new().name("idmrs-watcher".into()).spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(interval) {
                shared.scan(false, recent);
            }
        });
        match spawned {
            Ok(handle) => {
                *thread = Some((stop, handle));
                true
            }
            Err(_) => false,
        }
    }

    pub fn stop(&self) {
        if let Some((stop, handle)) = lock(&self.thread).take() {
            drop(stop);
            let _ = handle.join();
        }
    }

    /// All known downloads, most recently updated first.
    pub fn snapshot(&self) -> Vec<Status> {
        let mut items: Vec<Status> = lock(&self.shared.inner).items.values().cloned().collect();
        items.sort_by(|a, b| b.updated.total_cmp(&a.updated));
        items
    }

    /// Most recently updated log for `url` with activity after `since`.
    pub fn find(&self, url: &str, since: Option<f64>) -> Option<Status> {
        let key = normalize_url(url);
        lock(&self.shared.inner)
            .items
            .values()
            .filter(|s| s.url.as_deref().is_some_and(|u| normalize_url(u) == key))
            .filter(|s| since.is_none_or(|t| s.updated >= t - 5.0))
            .max_by(|a, b| a.updated.total_cmp(&b.updated))
            .cloned()
    }

    /// Block until the download of `url` is final or `timeout` (None = no limit) passes.
    pub fn wait_final(
        &self,
        url: &str,
        since: Option<f64>,
        timeout: Option<Duration>,
        grace: f64,
        mut on_change: impl FnMut(&Status),
    ) -> Option<Status> {
        let start = Instant::now();
        let mut last: Option<(String, Option<u64>)> = None;
        let mut state_since = Instant::now();
        loop {
            let status = self.find(url, since);
            if let Some(s) = &status {
                let sig = (s.state.clone(), s.downloaded);
                if last.as_ref() != Some(&sig) {
                    if last.as_ref().map(|l| &l.0) != Some(&s.state) {
                        state_since = Instant::now();
                    }
                    last = Some(sig);
                    on_change(s);
                }
                if is_final(&s.state, state_since.elapsed().as_secs_f64(), grace) {
                    return status;
                }
            }
            if timeout.is_some_and(|t| start.elapsed() > t) {
                return status;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

impl Drop for LogWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_matchers() {
        assert_eq!(match_url("x Url https://a/b c"), Some("https://a/b"));
        assert_eq!(match_url("Url file://a"), None);
        assert_eq!(match_progress("time 3, speed 40, downl 500"), Some((3, 40, 500)));
        assert_eq!(normalize_url(" HTTP://A/b%20c/#frag "), "http://a/b c");
    }

    #[test]
    fn finality() {
        assert!(is_final("complete", 0.0, 10.0));
        assert!(!is_final("error", 3.0, 10.0));
        assert!(is_final("cancelled", 10.0, 10.0));
    }
}
