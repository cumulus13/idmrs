// File        : idmrs/src/config.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : idm.ini next to the executable, plus .env, with the lookup order
//               observed in pyidm (envdot): ini value, else environment variable.
//               Hand-rolled so backslashes in Windows paths are never treated
//               as escapes and comments survive a write.

use std::path::{Path, PathBuf};

pub struct Config {
    path: PathBuf,
    lines: Vec<String>,
}

fn section_name(line: &str) -> Option<String> {
    let t = line.trim();
    t.strip_prefix('[')?.strip_suffix(']').map(|s| s.trim().to_lowercase())
}

fn key_value(line: &str) -> Option<(String, &str)> {
    let t = line.trim();
    if t.starts_with('#') || t.starts_with(';') || t.starts_with('[') {
        return None;
    }
    let (k, v) = t.split_once(['=', ':'])?;
    Some((k.trim().to_lowercase(), v.trim()))
}

fn falsy(v: &str) -> bool {
    matches!(v.trim().to_lowercase().as_str(), "" | "0" | "false" | "no" | "off")
}

/// Loads `./.env` into the process environment. As in pyidm, values from the file
/// override variables already set in the shell. Call before starting any thread.
pub fn load_dotenv() {
    let Ok(text) = std::fs::read_to_string(".env") else { return };
    for (k, v) in parse_dotenv(&text) {
        std::env::set_var(k, v);
    }
}

fn parse_dotenv(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, mut v) = (k.trim(), v.trim());
        if k.is_empty() || k.contains('\0') || v.contains('\0') {
            continue;
        }
        if v.len() >= 2 && (v.starts_with('"') && v.ends_with('"') || v.starts_with('\'') && v.ends_with('\'')) {
            v = &v[1..v.len() - 1];
        }
        out.push((k.to_string(), v.to_string()));
    }
    out
}

impl Config {
    /// Load `idm.ini` from the executable's folder (missing file = empty config).
    pub fn load() -> Self {
        let path = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("idm.ini");
        Self::load_from(path)
    }

    pub fn load_from(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let text = std::fs::read(&path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let lines = text.trim_start_matches('\u{feff}').lines().map(str::to_string).collect();
        Self { path, lines }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn ini_value(&self, section: &str, option: &str) -> Option<&str> {
        let mut current = String::new();
        let mut found = None;
        for line in &self.lines {
            if let Some(s) = section_name(line) {
                current = s;
            } else if current == section {
                if let Some((k, v)) = key_value(line) {
                    if k == option {
                        found = Some(v);
                    }
                }
            }
        }
        found
    }

    /// `get("DOWNLOAD_PATH")` reads `[download] path`; when that is missing or
    /// empty the environment variable `DOWNLOAD_PATH` is used.
    pub fn get(&self, key: &str) -> Option<String> {
        let (section, option) = key.split_once('_').unwrap_or((key, key));
        self.ini_value(&section.to_lowercase(), &option.to_lowercase())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| std::env::var(key).ok().filter(|v| !v.is_empty()))
    }

    /// True only for an explicit truthy value (unset/empty/0/false/no/off = false).
    pub fn get_bool(&self, key: &str) -> bool {
        self.get(key).is_some_and(|v| !falsy(&v))
    }

    /// pyidm prints the success message unless `[debug] verbose` is explicitly false.
    pub fn announce(&self) -> bool {
        self.get("DEBUG_VERBOSE").is_none_or(|v| !falsy(&v))
    }

    pub fn write_config(&mut self, section: &str, option: &str, value: &str) -> anyhow::Result<()> {
        let (section, option) = (section.trim().to_lowercase(), option.trim().to_lowercase());
        if section.is_empty()
            || option.is_empty()
            || [&section, &option].iter().any(|s| s.contains(['[', ']', '=', ':', '\r', '\n']))
            || value.contains(['\r', '\n'])
        {
            anyhow::bail!("INVALID config parameter/argument !");
        }
        let entry = format!("{option} = {value}");
        let mut current = String::new();
        let (mut existing, mut insert_at) = (None, None);
        for (i, line) in self.lines.iter().enumerate() {
            if let Some(s) = section_name(line) {
                current = s;
                if current == section {
                    insert_at = Some(i + 1);
                }
            } else if current == section {
                if !line.trim().is_empty() {
                    insert_at = Some(i + 1);
                }
                if key_value(line).is_some_and(|(k, _)| k == option) {
                    existing = Some(i);
                }
            }
        }
        match (existing, insert_at) {
            (Some(i), _) => self.lines[i] = entry,
            (None, Some(i)) => self.lines.insert(i, entry),
            (None, None) => {
                if self.lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    self.lines.push(String::new());
                }
                self.lines.push(format!("[{section}]"));
                self.lines.push(entry);
            }
        }
        std::fs::write(&self.path, self.lines.join("\n") + "\n")
            .map_err(|e| anyhow::anyhow!("cannot write {}: {e}", self.path.display()))
    }

    pub fn print_docs(&self) {
        print_docs();
    }
}

/// `--config doc`
pub fn print_docs() {
    use colored::Colorize;
    println!("{}\n", "uppercase words is VALUE NAME".bright_cyan());
    for line in [
        "download:path:DIR_NAME",
        "download:confirm:1 or 0",
        "data:user_agent:STRING",
        "debug:verbose:1 or 0",
        "server:host:HOST",
        "server:port:PORT",
        "server:token:TOKEN",
        "server:no_webui:1 or 0",
        "server:job_ttl:SECONDS",
        "server:jobs_file:FILE",
        "server:no_persist:1 or 0",
        "agent:url:URL",
        "agent:token:TOKEN",
        "watcher:log_dir:DIR_NAME",
        "watcher:interval:SECONDS",
        "watcher:disable:1 or 0",
    ] {
        println!("{}", line.bright_yellow());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_paths_comments_and_writes_survive() {
        let p = std::env::temp_dir().join(format!("idmrs-cfg-{}.ini", std::process::id()));
        std::fs::write(&p, "# keep me\n[download]\npath = c:\\new\\tmp\nconfirm = \n\n[debug]\nverbose = 0\n").unwrap();
        let mut c = Config::load_from(&p);
        assert_eq!(c.get("DOWNLOAD_PATH").as_deref(), Some("c:\\new\\tmp"));
        assert!(!c.get_bool("DOWNLOAD_CONFIRM"));
        assert!(!c.announce());
        c.write_config("download", "confirm", "1").unwrap();
        c.write_config("agent", "url", "http://h:8899").unwrap();
        let c = Config::load_from(&p);
        assert!(c.get_bool("DOWNLOAD_CONFIRM"));
        assert_eq!(c.get("AGENT_URL").as_deref(), Some("http://h:8899"));
        assert!(std::fs::read_to_string(&p).unwrap().starts_with("# keep me\n"));
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn dotenv() {
        let v = parse_dotenv("# c\nexport A=1\nB=\"x y\"\nbad\n");
        assert_eq!(v, vec![("A".into(), "1".into()), ("B".into(), "x y".into())]);
    }
}
