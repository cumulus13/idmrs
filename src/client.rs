// File        : idmrs/src/client.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : Client for an agent server, any OS (port of the client half of
//               idm/server.py). Environment proxies are never used.

use crate::server::JobView;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct AgentError {
    message: String,
    /// HTTP status when the agent answered, None for network errors.
    pub code: Option<u16>,
}

/// Request options; unset and empty values are not sent.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SendOptions {
    pub path: Option<String>,
    pub output: Option<String>,
    pub referrer: Option<String>,
    /// String or `{name: value}`.
    pub cookie: Option<Value>,
    /// String or `{name: value}`.
    pub post_data: Option<Value>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub confirm: Option<bool>,
    pub user_agent: Option<String>,
    pub add_only: Option<bool>,
}

fn request(
    method: &str,
    agent: &str,
    path: &str,
    payload: Option<&Value>,
    token: Option<&str>,
) -> Result<Value, AgentError> {
    let agent = if agent.contains("://") { agent.to_string() } else { format!("http://{agent}") };
    let url = format!("{}{path}", agent.trim_end_matches('/'));
    let http = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
    let mut req = http.request(method, &url);
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        req = req.set("X-Token", t);
    }
    let unreachable = |e: String| AgentError { message: format!("Cannot reach agent server {agent}: {e}"), code: None };
    let result = match payload {
        Some(p) => req.set("Content-Type", "application/json").send_string(&p.to_string()),
        None => req.call(),
    };
    match result {
        Ok(resp) => {
            let text = resp.into_string().map_err(|e| unreachable(e.to_string()))?;
            serde_json::from_str(&text).map_err(|e| unreachable(format!("invalid JSON reply: {e}")))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let reason = resp.status_text().to_string();
            let msg = resp
                .into_string()
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                .unwrap_or(reason);
            Err(AgentError { message: format!("Agent server replied HTTP {code}: {msg}"), code: Some(code) })
        }
        Err(e) => Err(unreachable(e.to_string())),
    }
}

/// POST links to `/send` (or `/add`). Returns `{"queued": N, "jobs": [ids]}`.
pub fn agent_send(
    agent: &str,
    urls: &[String],
    opts: &SendOptions,
    token: Option<&str>,
    endpoint: &str,
) -> Result<Value, AgentError> {
    let mut payload = json!(opts);
    if let Some(m) = payload.as_object_mut() {
        m.retain(|_, v| !v.is_null() && v.as_str() != Some(""));
        m.insert("urls".into(), json!(urls));
    }
    request("POST", agent, endpoint, Some(&payload), token)
}

pub fn agent_get(agent: &str, path: &str, token: Option<&str>) -> Result<Value, AgentError> {
    request("GET", agent, path, None, token)
}

fn job(agent: &str, id: &str, token: Option<&str>) -> Result<JobView, AgentError> {
    let v = agent_get(agent, &format!("/jobs/{id}"), token)?;
    serde_json::from_value(v).map_err(|e| AgentError { message: format!("unexpected job reply: {e}"), code: None })
}

type Signature = (String, Option<u64>);

/// Iterator returned by [`agent_poll`]: yields a view whenever a job's state or
/// downloaded bytes change, and once more when it is final.
pub struct Poll {
    agent: String,
    token: Option<String>,
    pub tracked: bool,
    deadline: Option<Instant>,
    interval: Duration,
    grace: f64,
    pending: Vec<String>,
    round: VecDeque<String>,
    seen: HashMap<String, (Signature, Instant)>,
    failed: bool,
}

pub fn agent_poll(
    agent: &str,
    ids: &[String],
    token: Option<&str>,
    timeout: Option<Duration>,
    interval: Duration,
    grace: f64,
) -> Result<Poll, AgentError> {
    let tracked = agent_get(agent, "/health", token)?.get("watcher").and_then(Value::as_bool).unwrap_or(false);
    Ok(Poll {
        agent: agent.into(),
        token: token.map(str::to_string),
        tracked,
        deadline: timeout.and_then(|t| Instant::now().checked_add(t)),
        interval,
        grace,
        pending: ids.to_vec(),
        round: ids.iter().cloned().collect(),
        seen: HashMap::new(),
        failed: false,
    })
}

impl Iterator for Poll {
    type Item = Result<JobView, AgentError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.failed || self.pending.is_empty() {
                return None;
            }
            let Some(id) = self.round.pop_front() else {
                if self.deadline.is_some_and(|d| Instant::now() > d) {
                    return None;
                }
                std::thread::sleep(self.interval);
                self.round = self.pending.iter().cloned().collect();
                continue;
            };
            let view = match job(&self.agent, &id, self.token.as_deref()) {
                Ok(v) => v,
                Err(e) if e.code == Some(404) => {
                    self.pending.retain(|p| *p != id);
                    return Some(Ok(JobView {
                        id,
                        url: None,
                        status: "gone".into(),
                        state: "removed".into(),
                        error: Some("job not found on the agent (expired or removed)".into()),
                        time: None,
                        download: None,
                    }));
                }
                Err(e) => {
                    self.failed = true;
                    return Some(Err(e));
                }
            };
            let sig = (view.state.clone(), view.download.as_ref().and_then(|d| d.downloaded));
            let prev = self.seen.get(&id);
            let changed = prev.is_none_or(|p| p.0 != sig);
            if changed {
                let since = match prev {
                    Some(p) if p.0 .0 == sig.0 => p.1,
                    _ => Instant::now(),
                };
                self.seen.insert(id.clone(), (sig, since));
            }
            let stable = self.seen.get(&id).map_or(0.0, |s| s.1.elapsed().as_secs_f64());
            let done = (!self.tracked && (view.state == "sent" || view.state == "added"))
                || crate::is_final(&view.state, stable, self.grace);
            if done {
                self.pending.retain(|p| *p != id);
            }
            if changed || done {
                return Some(Ok(view));
            }
        }
    }
}

/// Block until every job is final. Returns (views by id, tracked). `tracked` is
/// false when the agent has no log watcher (completion cannot be known).
pub fn agent_wait(
    agent: &str,
    ids: &[String],
    token: Option<&str>,
    timeout: Option<Duration>,
    interval: Duration,
    grace: f64,
    mut on_change: impl FnMut(&JobView),
) -> Result<(HashMap<String, JobView>, bool), AgentError> {
    let mut poll = agent_poll(agent, ids, token, timeout, interval, grace)?;
    let mut last: HashMap<String, Signature> = HashMap::new();
    let mut all = HashMap::new();
    for view in &mut poll {
        let view = view?;
        let sig = (view.state.clone(), view.download.as_ref().and_then(|d| d.downloaded));
        if last.get(&view.id) != Some(&sig) {
            last.insert(view.id.clone(), sig);
            on_change(&view);
        }
        all.insert(view.id.clone(), view);
    }
    Ok((all, poll.tracked))
}

/// Small client object for an agent server.
pub struct AgentClient {
    pub agent: String,
    pub token: Option<String>,
}

impl AgentClient {
    pub fn new(agent: impl Into<String>, token: Option<String>) -> Self {
        Self { agent: agent.into(), token }
    }

    fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    fn ids(v: Value) -> Vec<String> {
        serde_json::from_value(v.get("jobs").cloned().unwrap_or_default()).unwrap_or_default()
    }

    pub fn health(&self) -> Result<Value, AgentError> {
        agent_get(&self.agent, "/health", self.token())
    }

    /// Send links and start them. Returns job ids.
    pub fn send(&self, urls: &[String], opts: &SendOptions) -> Result<Vec<String>, AgentError> {
        agent_send(&self.agent, urls, opts, self.token(), "/send").map(Self::ids)
    }

    /// Only add to IDM's queue.
    pub fn add(&self, urls: &[String], opts: &SendOptions) -> Result<Vec<String>, AgentError> {
        agent_send(&self.agent, urls, opts, self.token(), "/add").map(Self::ids)
    }

    pub fn job(&self, id: &str) -> Result<JobView, AgentError> {
        job(&self.agent, id, self.token())
    }

    pub fn state(&self, id: &str) -> Result<String, AgentError> {
        self.job(id).map(|j| j.state)
    }

    pub fn jobs(&self) -> Result<Vec<JobView>, AgentError> {
        let v = agent_get(&self.agent, "/jobs", self.token())?;
        serde_json::from_value(v.get("jobs").cloned().unwrap_or_default())
            .map_err(|e| AgentError { message: format!("unexpected jobs reply: {e}"), code: None })
    }

    /// Every download seen in IDM's log files.
    pub fn downloads(&self) -> Result<Value, AgentError> {
        let v = agent_get(&self.agent, "/downloads", self.token())?;
        Ok(v.get("downloads").cloned().unwrap_or_else(|| json!([])))
    }

    /// Remove a job from the agent's list (IDM is not touched).
    pub fn remove(&self, id: &str) -> Result<Value, AgentError> {
        request("DELETE", &self.agent, &format!("/jobs/{id}"), None, self.token())
    }

    /// Remove all finished jobs. Returns how many.
    pub fn clear(&self) -> Result<u64, AgentError> {
        let v = request("POST", &self.agent, "/jobs/clear", Some(&json!({})), self.token())?;
        Ok(v.get("cleared").and_then(Value::as_u64).unwrap_or(0))
    }

    pub fn poll(&self, ids: &[String], timeout: Option<Duration>) -> Result<Poll, AgentError> {
        agent_poll(&self.agent, ids, self.token(), timeout, Duration::from_secs(2), 10.0)
    }

    pub fn wait(&self, ids: &[String], timeout: Option<Duration>) -> Result<HashMap<String, JobView>, AgentError> {
        agent_wait(&self.agent, ids, self.token(), timeout, Duration::from_secs(2), 10.0, |_| {}).map(|r| r.0)
    }
}
