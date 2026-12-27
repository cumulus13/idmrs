// File        : idmrs/src/notify.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : Notification channels: ntfy, GNTP (Growl, hand-rolled over TCP),
//               Telegram and a JSON webhook. Secrets never appear in errors.

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(8);
pub const EVENTS: [&str; 3] = ["completed", "failed", "removed"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifySettings {
    /// Which events are pushed to the channels below.
    pub events: Vec<String>,
    pub ntfy_url: String,
    pub ntfy_topic: String,
    pub ntfy_token: String,
    pub gntp_host: String,
    pub gntp_port: u16,
    pub gntp_password: String,
    pub telegram_token: String,
    pub telegram_chat: String,
    pub webhook_url: String,
}

impl Default for NotifySettings {
    fn default() -> Self {
        Self {
            events: vec!["completed".into(), "failed".into()],
            ntfy_url: "https://ntfy.sh".into(),
            ntfy_topic: String::new(),
            ntfy_token: String::new(),
            gntp_host: String::new(),
            gntp_port: 23053,
            gntp_password: String::new(),
            telegram_token: String::new(),
            telegram_chat: String::new(),
            webhook_url: String::new(),
        }
    }
}

fn post(url: &str, bearer: &str, body: serde_json::Value) -> Result<(), String> {
    let mut req = ureq::AgentBuilder::new().timeout(TIMEOUT).build().post(url).set("Content-Type", "application/json");
    if !bearer.is_empty() {
        req = req.set("Authorization", &format!("Bearer {bearer}"));
    }
    match req.send_string(&body.to_string()) {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
        // The transport error text contains the URL, which may hold a secret.
        Err(ureq::Error::Transport(t)) => Err(format!("{}: {}", t.kind(), t.message().unwrap_or("connection failed"))),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// `GNTP/1.0 <type> NONE [SHA256:<keyhash>.<salt>]`
fn gntp_header(kind: &str, password: &str, salt: &[u8]) -> String {
    if password.is_empty() {
        return format!("GNTP/1.0 {kind} NONE\r\n");
    }
    let key = Sha256::new().chain_update(password.as_bytes()).chain_update(salt).finalize();
    format!("GNTP/1.0 {kind} NONE SHA256:{}.{}\r\n", hex(&Sha256::digest(key)), hex(salt))
}

/// Header values must stay on one line.
fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

fn gntp_exchange(cfg: &NotifySettings, message: &str) -> Result<(), String> {
    let io = |e: std::io::Error| e.to_string();
    let addr = (cfg.gntp_host.as_str(), cfg.gntp_port)
        .to_socket_addrs()
        .map_err(io)?
        .next()
        .ok_or("cannot resolve GNTP host")?;
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT).map_err(io)?;
    stream.set_read_timeout(Some(TIMEOUT)).map_err(io)?;
    stream.set_write_timeout(Some(TIMEOUT)).map_err(io)?;
    stream.write_all(message.as_bytes()).map_err(io)?;
    let mut reply = [0u8; 512];
    let n = stream.read(&mut reply).map_err(io)?;
    let first = String::from_utf8_lossy(&reply[..n]).lines().next().unwrap_or("").to_string();
    if first.starts_with("GNTP/1.0 -OK") {
        Ok(())
    } else {
        Err(format!("receiver answered: {first}"))
    }
}

fn gntp(cfg: &NotifySettings, event: &str, title: &str, text: &str) -> Result<(), String> {
    let mut salt = [0u8; 16];
    getrandom::getrandom(&mut salt).map_err(|e| e.to_string())?;
    let mut register = gntp_header("REGISTER", &cfg.gntp_password, &salt);
    register.push_str("Application-Name: idmrs\r\nNotifications-Count: 4\r\n\r\n");
    for name in EVENTS.iter().chain(&["test"]) {
        register.push_str(&format!("Notification-Name: {name}\r\nNotification-Enabled: True\r\n\r\n"));
    }
    gntp_exchange(cfg, &register)?;
    let notify = format!(
        "{}Application-Name: idmrs\r\nNotification-Name: {event}\r\nNotification-Title: {}\r\nNotification-Text: {}\r\n\r\n",
        gntp_header("NOTIFY", &cfg.gntp_password, &salt),
        one_line(title),
        one_line(text)
    );
    gntp_exchange(cfg, &notify)
}

/// Send to every configured channel. Returns (channel, result).
pub fn send(cfg: &NotifySettings, event: &str, title: &str, text: &str) -> Vec<(&'static str, Result<(), String>)> {
    let mut out = Vec::new();
    let failed = event == "failed";
    if !cfg.ntfy_url.is_empty() && !cfg.ntfy_topic.is_empty() {
        let body = json!({"topic": cfg.ntfy_topic, "title": title, "message": text,
                          "priority": if failed { 4 } else { 3 }, "tags": [if failed { "x" } else { "bell" }]});
        out.push(("ntfy", post(&cfg.ntfy_url, &cfg.ntfy_token, body)));
    }
    if !cfg.gntp_host.is_empty() {
        out.push(("gntp", gntp(cfg, event, title, text)));
    }
    if !cfg.telegram_token.is_empty() && !cfg.telegram_chat.is_empty() {
        let url = format!("https://api.telegram.org/bot{}/sendMessage", cfg.telegram_token);
        let body = json!({"chat_id": cfg.telegram_chat, "text": format!("{title}\n{text}")});
        out.push(("telegram", post(&url, "", body)));
    }
    if !cfg.webhook_url.is_empty() {
        let body = json!({"event": event, "title": title, "message": text, "time": crate::watcher::now()});
        out.push(("webhook", post(&cfg.webhook_url, "", body)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gntp_talks_to_a_receiver() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = NotifySettings {
            gntp_host: "127.0.0.1".into(),
            gntp_port: listener.local_addr().unwrap().port(),
            gntp_password: "pw".into(),
            ..Default::default()
        };
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for mut s in listener.incoming().take(2).flatten() {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap();
                seen.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                s.write_all(b"GNTP/1.0 -OK NONE\r\n\r\n").unwrap();
            }
            seen
        });
        gntp(&cfg, "completed", "T\r\nX: y", "body").unwrap();
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("GNTP/1.0 REGISTER NONE SHA256:"));
        assert!(seen[1].contains("Notification-Title: T  X: y\r\n"));
    }
}
