//! Web panel API over real HTTP with a fake downloader.
use idmrs::server::RunningServer;
use idmrs::{AgentServer, Downloader, LogWatcher, SendLinkRequest, ServerOptions};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
struct Mock(Arc<Mutex<Vec<String>>>);

impl Downloader for Mock {
    fn download(&self, req: &SendLinkRequest) -> Result<(), String> {
        self.0.lock().unwrap().push(req.link.clone());
        Ok(())
    }
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("idmrs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn start(dir: &Path, mock: &Mock) -> RunningServer {
    let opts = ServerOptions {
        port: 0,
        jobs_file: Some(dir.join("jobs.json")),
        settings_file: Some(dir.join("panel.json")),
        ..Default::default()
    };
    let watcher = LogWatcher::new(Some(dir.to_path_buf()), 0.1);
    AgentServer::new(Arc::new(mock.clone()), opts, Some(watcher)).unwrap().start().unwrap()
}

/// (status, Set-Cookie value, JSON body)
fn http(addr: SocketAddr, method: &str, path: &str, headers: &str, body: Option<Value>) -> (u16, String, Value) {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut s = TcpStream::connect(addr).unwrap();
    let ctype = if body.is_empty() { "" } else { "Content-Type: application/json\r\n" };
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{ctype}{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let cookie = head
        .lines()
        .find_map(|l| l.strip_prefix("Set-Cookie: "))
        .map(|c| c.split(';').next().unwrap().to_string())
        .unwrap_or_default();
    (status, cookie, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn post(addr: SocketAddr, path: &str, body: Value) -> (u16, Value) {
    let r = http(addr, "POST", path, "", Some(body));
    (r.0, r.2)
}

fn state(addr: SocketAddr) -> Value {
    http(addr, "GET", "/api/state", "", None).2
}

fn wait(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn password_sessions_and_csrf() {
    let (dir, mock) = (temp("auth"), Mock::default());
    let server = start(&dir, &mock);
    let a = server.addr();
    assert_eq!(http(a, "GET", "/api/state", "", None).0, 200, "open until a password is set");
    assert_eq!(post(a, "/api/password", json!({"new": "short"})).0, 400);
    let (code, cookie, _) = http(a, "POST", "/api/password", "", Some(json!({"new": "hunter2hunter2"})));
    assert_eq!(code, 200);
    assert!(cookie.starts_with("idmrs_session="));
    assert_eq!(http(a, "GET", "/api/state", "", None).0, 401);
    assert_eq!(http(a, "GET", "/jobs", "", None).0, 401, "legacy API is protected too");
    assert_eq!(post(a, "/send", json!({"url": "http://h/x"})).0, 401);
    let c = format!("Cookie: {cookie}\r\n");
    assert_eq!(http(a, "GET", "/api/state", &c, None).0, 200);
    let add = json!({"urls": ["http://h/x"]});
    assert_eq!(http(a, "POST", "/api/add", &c, Some(add.clone())).0, 401, "no CSRF header");
    let evil = format!("{c}X-Requested-With: idmrs\r\nOrigin: http://evil.example\r\n");
    assert_eq!(http(a, "POST", "/api/add", &evil, Some(add.clone())).0, 401);
    let good = format!("{c}X-Requested-With: idmrs\r\n");
    assert_eq!(http(a, "POST", "/api/add", &good, Some(add)).0, 202);
    assert_eq!(http(a, "POST", "/api/logout", &good, Some(json!({}))).0, 200);
    assert_eq!(http(a, "GET", "/api/state", &c, None).0, 401);
    for _ in 0..5 {
        assert_eq!(post(a, "/api/login", json!({"password": "wrong"})).0, 401);
    }
    assert_eq!(post(a, "/api/login", json!({"password": "hunter2hunter2"})).0, 429);
    assert!(!std::fs::read_to_string(dir.join("panel.json")).unwrap().contains("hunter2"));
}

#[test]
fn queue_order_hold_restart_and_slots() {
    let (dir, mock) = (temp("queue"), Mock::default());
    let mut server = start(&dir, &mock);
    let a = server.addr();
    assert_eq!(post(a, "/api/queue", json!({"paused": true})).0, 200);
    let urls: Vec<String> = (1..=4).map(|i| format!("http://h/{i}")).collect();
    let ids = post(a, "/api/add", json!({"urls": urls})).1["jobs"].clone();
    let act = |addr, action: &str, which: &[usize]| {
        let picked: Vec<&Value> = which.iter().map(|&i| &ids[i]).collect();
        post(addr, "/api/action", json!({"action": action, "ids": picked}))
    };
    assert_eq!(act(a, "top", &[3]).1["changed"], 1); // 4 1 2 3
    assert_eq!(act(a, "down", &[3]).1["changed"], 1); // 1 4 2 3
    assert_eq!(act(a, "up", &[2]).1["changed"], 1); // 1 4 3 2
    assert_eq!(act(a, "bottom", &[0]).1["changed"], 1); // 4 3 2 1
    assert_eq!(act(a, "hold", &[1]).1["changed"], 1);
    assert!(mock.0.lock().unwrap().is_empty(), "paused queue sends nothing");

    // Unsent links survive a restart, in order.
    server.stop();
    let server = start(&dir, &mock);
    let a = server.addr();
    let slots = json!({"max_active": 1, "paused": false});
    assert_eq!(post(a, "/api/queue", slots).0, 200);
    wait("first", || mock.0.lock().unwrap().len() == 1);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(*mock.0.lock().unwrap(), ["http://h/4"], "one slot: the next link waits");
    std::fs::write(dir.join("4.log"), "Url http://h/4\nDownload complete.\n").unwrap();
    wait("second", || mock.0.lock().unwrap().len() == 2);
    assert_eq!(mock.0.lock().unwrap()[1], "http://h/3");
    assert_eq!(act(a, "resume", &[1]).1["changed"], 1);
    assert_eq!(state(a)["counts"]["completed"], 1);
}

#[test]
fn speed_delete_purge_and_notifications() {
    let (dir, mock) = (temp("del"), Mock::default());
    let hook = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", hook.local_addr().unwrap());
    let server = start(&dir, &mock);
    let a = server.addr();
    let (code, view) = post(a, "/api/settings", json!({"webhook_url": url, "events": ["completed"]}));
    assert_eq!(code, 200);
    assert_eq!(view["webhook_url_set"], true);
    assert!(!view.to_string().contains("/hook"), "secrets are never returned");
    let received = std::thread::spawn(move || {
        let (mut s, _) = hook.accept().unwrap();
        let mut seen = String::new();
        let mut buf = [0u8; 4096];
        while !seen.contains("\"time\"") {
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0);
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        seen
    });

    let ids = post(a, "/api/add", json!({"urls": ["http://h/f.bin", "http://h/g.bin"], "path": dir})).1["jobs"].clone();
    wait("sent", || mock.0.lock().unwrap().len() == 2);
    let log = dir.join("1.log");
    let output = dir.join("f.bin");
    let mut text =
        format!("Adding file Url http://h/f.bin to file {}\ntime 1, speed 1, downl 1000\n", output.display());
    std::fs::write(&log, &text).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    text.push_str("time 2, speed 1, downl 901000\n");
    std::fs::write(&log, &text).unwrap();
    wait("speed", || state(a)["speed"].as_u64().unwrap_or(0) > 0);

    std::fs::write(&output, "data").unwrap();
    std::fs::write(&log, text + "Download complete.\n").unwrap();
    wait("completed", || state(a)["counts"]["completed"] == 1);
    let hook_request = received.join().unwrap();
    assert!(hook_request.contains("\"event\":\"completed\"") && hook_request.contains("http://h/f.bin"));
    assert!(state(a)["events"].as_array().unwrap().iter().any(|e| e["kind"] == "completed"));

    assert_eq!(post(a, "/api/purge", json!({"groups": ["active"]})).0, 400);
    let (code, r) = post(a, "/api/purge", json!({"groups": ["completed"], "delete_files": true}));
    assert_eq!((code, &r["changed"], &r["files_deleted"]), (200, &json!(1), &json!(1)));
    assert!(!output.exists());

    // A file of a download that is not complete is never touched.
    let other = dir.join("g.bin");
    std::fs::write(dir.join("2.log"), format!("Url http://h/g.bin to file {}\nCancel by user.\n", other.display()))
        .unwrap();
    wait("cancelled", || state(a)["counts"]["failed"] == 1);
    std::fs::write(&other, "keep").unwrap();
    let r = post(a, "/api/action", json!({"action": "remove", "ids": [ids[1]], "delete_files": true})).1;
    assert_eq!((&r["changed"], &r["files_deleted"]), (&json!(1), &json!(0)));
    assert!(other.exists());
}

#[test]
fn damaged_settings_refuse_to_start() {
    let dir = temp("bad");
    std::fs::write(dir.join("panel.json"), "{oops").unwrap();
    let opts = ServerOptions { port: 0, settings_file: Some(dir.join("panel.json")), ..Default::default() };
    assert!(AgentServer::new(Arc::new(Mock::default()), opts, None).unwrap().start().is_err());
}
