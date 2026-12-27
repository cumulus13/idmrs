// File        : idmrs/src/server/auth.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : Web panel password (argon2id), sessions and login throttling.

use crate::watcher::lock;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MIN_PASSWORD: usize = 8;
pub const SESSION_IDLE: Duration = Duration::from_secs(24 * 3600);
const SESSION_MAX: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_SESSIONS: usize = 64;
const FAIL_WINDOW: Duration = Duration::from_secs(300);
const MAX_FAILURES: usize = 5;

pub fn hash_password(password: &str) -> Result<String, String> {
    if password.chars().count() < MIN_PASSWORD || password.len() > 1024 {
        return Err(format!("password must be {MIN_PASSWORD} to 1024 characters"));
    }
    let mut raw = [0u8; 16];
    getrandom::getrandom(&mut raw).map_err(|e| e.to_string())?;
    let salt = SaltString::encode_b64(&raw).map_err(|e| e.to_string())?;
    Argon2::default().hash_password(password.as_bytes(), &salt).map(|h| h.to_string()).map_err(|e| e.to_string())
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    password.len() <= 1024
        && PasswordHash::new(hash).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

#[derive(Default)]
pub struct Sessions {
    live: Mutex<HashMap<String, (Instant, Instant)>>, // id -> (created, last used)
    failures: Mutex<HashMap<String, Vec<Instant>>>,   // peer ip -> failed logins
}

impl Sessions {
    pub fn create(&self) -> Option<String> {
        let mut raw = [0u8; 32];
        getrandom::getrandom(&mut raw).ok()?;
        let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let now = Instant::now();
        let mut live = lock(&self.live);
        live.retain(|_, (c, u)| c.elapsed() < SESSION_MAX && u.elapsed() < SESSION_IDLE);
        if live.len() >= MAX_SESSIONS {
            let oldest = live.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| k.clone())?;
            live.remove(&oldest);
        }
        live.insert(id.clone(), (now, now));
        Some(id)
    }

    pub fn check(&self, id: &str) -> bool {
        let mut live = lock(&self.live);
        match live.get_mut(id) {
            Some((c, u)) if c.elapsed() < SESSION_MAX && u.elapsed() < SESSION_IDLE => {
                *u = Instant::now();
                true
            }
            Some(_) => {
                live.remove(id);
                false
            }
            None => false,
        }
    }

    pub fn remove(&self, id: &str) {
        lock(&self.live).remove(id);
    }

    /// Sign every session out except `keep`.
    pub fn remove_others(&self, keep: &str) {
        lock(&self.live).retain(|k, _| k == keep);
    }

    pub fn throttled(&self, peer: &str) -> bool {
        let mut f = lock(&self.failures);
        f.retain(|_, v| {
            v.retain(|t| t.elapsed() < FAIL_WINDOW);
            !v.is_empty()
        });
        f.get(peer).is_some_and(|v| v.len() >= MAX_FAILURES)
    }

    pub fn failed(&self, peer: &str) {
        lock(&self.failures).entry(peer.to_string()).or_default().push(Instant::now());
    }

    pub fn succeeded(&self, peer: &str) {
        lock(&self.failures).remove(peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_sessions_throttle() {
        assert!(hash_password("short").is_err());
        let h = hash_password("correct horse").unwrap();
        assert!(verify_password("correct horse", &h) && !verify_password("wrong horse", &h));
        let s = Sessions::default();
        let id = s.create().unwrap();
        assert!(s.check(&id) && !s.check("nope"));
        s.remove(&id);
        assert!(!s.check(&id));
        for _ in 0..MAX_FAILURES {
            assert!(!s.throttled("ip"));
            s.failed("ip");
        }
        assert!(s.throttled("ip"));
    }
}
