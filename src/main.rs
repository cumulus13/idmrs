// File        : idmrs/src/main.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : Command line downloader with/via Internet Download Manager:
//               local COM, agent server (--server) and agent client (--agent).
//               Port of IDMan.usage() in idm/idm.py.
// License     : MIT

use clap::{CommandFactory, Parser};
use clap_color_help::default_styles;
use clap_version_flag::colorful_version;
use colored::Colorize;
use idmrs::config::{load_dotenv, print_docs};
use idmrs::{
    agent_send, agent_wait, bring_to_top, default_jobs_file, require_com, set_panel_password, AgentServer, Config,
    DownloadMode, Downloader, IdmDownloader, LogWatcher, SendLinkRequest, SendOptions, ServerOptions, DEFAULT_HOST,
    DEFAULT_PORT,
};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// Command line downloader with/via Internet Download Manager (IDM)
#[derive(Parser, Debug)]
#[command(name = "idmrs", version, about, long_about = None, styles = default_styles())]
struct Args {
    /// URL to download, "c" to read the clipboard, or a text file with one link per line
    urls: Vec<String>,
    /// Path to save (default: current dir; on agent server: its configured path)
    #[arg(short, long)]
    path: Option<String>,
    /// Save with different name
    #[arg(short, long)]
    output: Option<String>,
    /// Confirm before download
    #[arg(short, long)]
    confirm: bool,
    /// Add link to IDM without start downloading
    #[arg(short, long)]
    add: bool,
    /// Url referrer
    #[arg(short, long)]
    referrer: Option<String>,
    /// Cookie string
    #[arg(short = 'C', long)]
    cookie: Option<String>,
    /// Post data string
    #[arg(short = 'D', long)]
    post_data: Option<String>,
    /// Username if required
    #[arg(short = 'U', long)]
    username: Option<String>,
    /// Password if required
    #[arg(short = 'P', long)]
    password: Option<String>,
    /// Send with custom User-Agent string (also: -ua)
    #[arg(long, visible_alias = "ua")]
    user_agent: Option<String>,
    /// Run agent server: receive links over HTTP and forward them to IDM
    #[arg(short, long)]
    server: bool,
    /// Agent server bind host (default: 127.0.0.1)
    #[arg(long)]
    host: Option<String>,
    /// Agent server port (default: 8899)
    #[arg(long)]
    port: Option<u16>,
    /// Agent server token (or env PYIDM_TOKEN), required if host is not loopback
    #[arg(long)]
    token: Option<String>,
    /// Send links to an agent server instead of local IDM, e.g. http://192.168.1.10:8899
    #[arg(short = 'A', long)]
    agent: Option<String>,
    /// Token for the agent server (or env PYIDM_TOKEN)
    #[arg(long)]
    agent_token: Option<String>,
    /// Ignore configured agent url, send to local IDM
    #[arg(long)]
    local: bool,
    /// Wait until the download is complete, exit code 2 on error/cancel/timeout
    #[arg(short, long)]
    wait: bool,
    /// Max seconds to wait with --wait (0 = forever)
    #[arg(long, default_value_t = 3600)]
    timeout: u64,
    /// Agent server: disable the web interface
    #[arg(long)]
    no_webui: bool,
    /// Check that IDM's COM interface can be used (sends nothing) and exit
    #[arg(long)]
    check_com: bool,
    /// Set the web panel password (asked interactively) and exit
    #[arg(long)]
    set_password: bool,
    /// Remove the web panel password and exit
    #[arg(long, conflicts_with = "set_password")]
    reset_password: bool,
    /// Agent server: disable IDM log watching (download state tracking)
    #[arg(long)]
    no_watcher: bool,
    /// Agent server: where jobs are saved (default: %APPDATA%\idmrs\jobs.json)
    #[arg(long)]
    jobs_file: Option<PathBuf>,
    /// Agent server: keep jobs in memory only (lost on restart)
    #[arg(long)]
    no_persist: bool,
    /// IDM log directory (default: %APPDATA%\IDM\DwnlData\<USERNAME>)
    #[arg(long)]
    log_dir: Option<PathBuf>,
    /// Verbose agent server log
    #[arg(short, long)]
    verbose: bool,
    /// Set config: section:option:value, or "doc" to list the valid names
    #[arg(long)]
    config: Option<String>,
}

fn red(msg: impl std::fmt::Display) -> colored::ColoredString {
    msg.to_string().bright_white().on_red()
}

/// Python's argparse accepts `-ua`; clap would read it as `-u -a`.
fn rewrite_ua(args: impl Iterator<Item = String>) -> Vec<String> {
    let mut literal = false;
    args.map(|a| {
        literal |= a == "--";
        match a.strip_prefix("-ua") {
            Some("") if !literal => "--user-agent".into(),
            Some(v) if !literal && v.starts_with('=') => format!("--user-agent{v}"),
            _ => a,
        }
    })
    .collect()
}

fn clipboard_text() -> anyhow::Result<String> {
    match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
        Ok(text) => Ok(text),
        Err(e) => {
            use std::io::Write;
            println!("Clipboard is not available: {e}");
            print!("Please re-input url download [q=quit/x=exit]: ");
            std::io::stdout().flush()?;
            let mut q = String::new();
            std::io::stdin().read_line(&mut q)?;
            match q.trim() {
                "" => anyhow::bail!("You not input URL Download !"),
                "q" | "x" | "exit" | "quit" => anyhow::bail!("quit ..."),
                url => Ok(url.to_string()),
            }
        }
    }
}

/// "c" -> clipboard lines, existing file -> one link per line, otherwise as is.
fn expand_urls(items: &[String]) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    for item in items {
        let text = if item == "c" {
            clipboard_text()?
        } else if std::path::Path::new(item).is_file() {
            let bytes = std::fs::read(item).map_err(|e| anyhow::anyhow!("cannot read {item}: {e}"))?;
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            item.clone()
        };
        out.extend(
            text.trim_start_matches('\u{feff}')
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_string),
        );
    }
    Ok(out)
}

fn show_state(url: &str, state: &str, downloaded: Option<u64>) {
    let bytes = downloaded.filter(|d| *d > 0).map(|d| format!(" ({d} bytes)")).unwrap_or_default();
    println!("{}", format!("[{state}] {url}{bytes}").bright_cyan());
}

fn token_for(flag: &Option<String>, cfg: &Config, key: &str) -> Option<String> {
    flag.clone()
        .filter(|t| !t.is_empty())
        .or_else(|| std::env::var("PYIDM_TOKEN").ok().filter(|t| !t.is_empty()))
        .or_else(|| cfg.get(key))
}

fn non_empty_path(cli: &Option<PathBuf>, cfg: &Config, key: &str) -> Option<PathBuf> {
    cli.clone().or_else(|| cfg.get(key).map(PathBuf::from))
}

/// `panel.json` lives next to the jobs file.
fn panel_file(args: &Args, cfg: &Config) -> PathBuf {
    non_empty_path(&args.jobs_file, cfg, "SERVER_JOBS_FILE")
        .unwrap_or_else(default_jobs_file)
        .with_file_name("panel.json")
}

fn password(args: &Args, cfg: &Config) -> anyhow::Result<ExitCode> {
    let file = panel_file(args, cfg);
    if args.reset_password {
        set_panel_password(&file, None)?;
    } else {
        let first = rpassword::prompt_password("New web panel password: ")?;
        if first != rpassword::prompt_password("Repeat: ")? {
            anyhow::bail!("passwords do not match");
        }
        set_panel_password(&file, Some(&first))?;
    }
    println!("{}", format!("Saved to {}. Restart a running agent server to apply.", file.display()).green());
    Ok(ExitCode::SUCCESS)
}

fn serve(args: &Args, cfg: &Config) -> anyhow::Result<ExitCode> {
    require_com()?;
    let host = args.host.clone().filter(|h| !h.is_empty()).or_else(|| cfg.get("SERVER_HOST"));
    let port = match args.port.filter(|p| *p != 0) {
        Some(p) => p,
        None => match cfg.get("SERVER_PORT") {
            Some(p) => p.trim().parse().map_err(|_| anyhow::anyhow!("INVALID port !"))?,
            None => DEFAULT_PORT,
        },
    };
    let mut defaults = Map::new();
    if let Some(p) = cfg.get("DOWNLOAD_PATH") {
        defaults.insert("path".into(), Value::String(p));
    }
    if cfg.get_bool("DOWNLOAD_CONFIRM") {
        defaults.insert("confirm".into(), Value::Bool(true));
    }
    if let Some(ua) = cfg.get("DATA_USER_AGENT") {
        defaults.insert("user_agent".into(), Value::String(ua));
    }

    let mut watcher = None;
    if !args.no_watcher && !cfg.get_bool("WATCHER_DISABLE") {
        let interval = cfg.get("WATCHER_INTERVAL").and_then(|v| v.trim().parse().ok()).unwrap_or(0.5);
        let w = LogWatcher::new(non_empty_path(&args.log_dir, cfg, "WATCHER_LOG_DIR"), interval);
        if w.available() {
            watcher = Some(w);
        } else {
            let dir = w.log_dir().map_or("unknown".into(), |d| d.display().to_string());
            let msg = format!("IDM log directory not found ({dir}): download completion tracking is off");
            println!("{}", msg.bright_yellow());
        }
    }

    let webui = !args.no_webui && !cfg.get_bool("SERVER_NO_WEBUI");
    let persist = !args.no_persist && !cfg.get_bool("SERVER_NO_PERSIST");
    let jobs_file =
        persist.then(|| non_empty_path(&args.jobs_file, cfg, "SERVER_JOBS_FILE").unwrap_or_else(default_jobs_file));
    let opts = ServerOptions {
        host: host.unwrap_or_else(|| DEFAULT_HOST.into()),
        port,
        token: token_for(&args.token, cfg, "SERVER_TOKEN"),
        defaults,
        verbose: args.verbose,
        webui,
        job_ttl: cfg.get("SERVER_JOB_TTL").and_then(|v| v.trim().parse().ok()).unwrap_or(3600),
        jobs_file: jobs_file.clone(),
        settings_file: Some(panel_file(args, cfg)),
        ..Default::default()
    };
    let (host, has_token) = (opts.host.clone(), opts.token.is_some());

    let (stop_tx, stop_rx) = mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = stop_tx.send(());
    })?;

    let downloader = Arc::new(IdmDownloader { announce: cfg.announce() });
    let mut server = AgentServer::new(downloader, opts, watcher)?.start()?;
    let auth = if has_token { "token required" } else { "no token, loopback only" };
    let banner =
        format!("idmrs agent server listening on http://{host}:{} ({auth}) - Ctrl+C to stop", server.addr().port());
    println!("{}", banner.blue().on_bright_yellow());
    let jobs = match &jobs_file {
        Some(f) => format!("{} ({} job(s) restored)", f.display(), server.restored()),
        None => "off (memory only)".into(),
    };
    let info = format!(
        "web ui: {} | completion tracking: {} | jobs file: {jobs}",
        if webui { "/" } else { "off" },
        if server.watching() { "on" } else { "off" },
    );
    println!("{}", info.bright_cyan());

    let _ = stop_rx.recv();
    server.stop();
    Ok(ExitCode::SUCCESS)
}

fn send_to_agent(args: &Args, cfg: &Config, agent: &str, urls: &[String]) -> anyhow::Result<ExitCode> {
    let token = token_for(&args.agent_token, cfg, "AGENT_TOKEN");
    let opts = SendOptions {
        path: args.path.clone(),
        output: args.output.clone(),
        referrer: args.referrer.clone(),
        cookie: args.cookie.clone().map(Value::String),
        post_data: args.post_data.clone().map(Value::String),
        username: args.username.clone(),
        password: args.password.clone(),
        confirm: args.confirm.then_some(true),
        user_agent: args.user_agent.clone(),
        add_only: args.add.then_some(true),
    };
    let res = agent_send(agent, urls, &opts, token.as_deref(), "/send")?;
    let queued = res.get("queued").and_then(Value::as_u64).unwrap_or(urls.len() as u64);
    println!("{}", format!("Sent {queued} link(s) to agent {agent}").blue().on_bright_yellow());
    if !args.wait || args.add {
        return Ok(ExitCode::SUCCESS);
    }
    let ids: Vec<String> = serde_json::from_value(res.get("jobs").cloned().unwrap_or_default()).unwrap_or_default();
    let timeout = (args.timeout > 0).then(|| Duration::from_secs(args.timeout));
    let waited = agent_wait(agent, &ids, token.as_deref(), timeout, Duration::from_secs(2), 10.0, |v| {
        show_state(v.url.as_deref().unwrap_or("-"), &v.state, v.download.as_ref().and_then(|d| d.downloaded));
    });
    match waited {
        Err(e) => {
            println!("{}", red(e));
            Ok(ExitCode::from(2))
        }
        Ok((_, false)) => {
            let msg = "Agent has no IDM log watcher: links were sent, completion cannot be tracked.";
            println!("{}", msg.bright_yellow());
            Ok(ExitCode::SUCCESS)
        }
        Ok((views, true)) => {
            Ok(if views.values().all(|v| v.state == "complete") { ExitCode::SUCCESS } else { ExitCode::from(2) })
        }
    }
}

fn send_local(args: &Args, cfg: &Config, urls: &[String]) -> anyhow::Result<ExitCode> {
    require_com()?;
    let watcher = (args.wait && !args.add)
        .then(|| LogWatcher::new(non_empty_path(&args.log_dir, cfg, "WATCHER_LOG_DIR"), 0.5))
        .and_then(|w| {
            if w.start() {
                return Some(w);
            }
            let dir = w.log_dir().map_or("unknown".into(), |d| d.display().to_string());
            println!("{}", format!("IDM log directory not found ({dir}): cannot wait for completion").bright_yellow());
            None
        });
    let started = idmrs::watcher::now();
    let download_path = match &args.path {
        Some(p) => p.clone(),
        None => std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    let mode = DownloadMode::from_flags(args.confirm || cfg.get_bool("DOWNLOAD_CONFIRM"), args.add);
    let downloader = IdmDownloader { announce: cfg.announce() };
    let mut sent = Vec::new();
    let mut failed = false;
    for url in urls {
        let req = SendLinkRequest {
            link: url.clone(),
            referrer: args.referrer.clone(),
            cookie: args.cookie.clone(),
            post_data: args.post_data.clone(),
            user: args.username.clone(),
            password: args.password.clone(),
            path_to_save: Some(download_path.clone()),
            output: args.output.clone(),
            user_agent: args.user_agent.clone().or_else(|| cfg.get("DATA_USER_AGENT")),
            mode,
        };
        match downloader.download(&req) {
            Ok(()) => sent.push(url),
            Err(_) => failed = true,
        }
    }
    let Some(watcher) = watcher else {
        return Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS });
    };
    let timeout = (args.timeout > 0).then(|| Duration::from_secs(args.timeout));
    for url in sent {
        let status = watcher.wait_final(url, Some(started), timeout, 10.0, |s| {
            show_state(s.url.as_deref().unwrap_or("-"), &s.state, s.downloaded)
        });
        failed |= status.is_none_or(|s| s.state != "complete");
    }
    Ok(if failed { ExitCode::from(2) } else { ExitCode::SUCCESS })
}

fn run(raw: Vec<String>) -> anyhow::Result<ExitCode> {
    let cfg = Config::load();
    if raw.len() == 1 {
        Args::command().print_help()?;
        if let Err(e) = require_com() {
            println!("{}", format!("\nNote: {e}").bright_yellow());
        }
        bring_to_top();
        return Ok(ExitCode::SUCCESS);
    }
    let args = Args::parse_from(raw);

    if let Some(value) = args.config.as_deref() {
        if value == "doc" {
            print_docs();
            return Ok(ExitCode::SUCCESS);
        }
        let parts: Vec<&str> = value.splitn(3, ':').collect();
        let [section, option, val] = parts[..] else { anyhow::bail!("INVALID config parameter/argument !") };
        let mut cfg = cfg;
        cfg.write_config(section, option, val)?;
        println!("{}", format!("Config updated: {section}:{option} ({})", cfg.path().display()).green());
        return Ok(ExitCode::SUCCESS);
    }

    if args.check_com {
        println!("{}", idmrs::diagnose_com()?.green());
        return Ok(ExitCode::SUCCESS);
    }
    if args.set_password || args.reset_password {
        return password(&args, &cfg);
    }
    if args.server {
        return serve(&args, &cfg);
    }
    let urls = expand_urls(&args.urls)?;
    let agent =
        if args.local { None } else { args.agent.clone().filter(|a| !a.is_empty()).or_else(|| cfg.get("AGENT_URL")) };
    if agent.is_none() && args.agent_token.is_some() {
        let msg = "--agent-token is ignored: no agent given (-A URL, or config agent:url). Sending to local IDM.";
        eprintln!("{}", msg.bright_yellow());
    }
    match agent {
        Some(agent) => send_to_agent(&args, &cfg, &agent, &urls),
        None => send_local(&args, &cfg, &urls),
    }
}

fn main() -> ExitCode {
    let raw = rewrite_ua(std::env::args());
    if raw.len() == 2 && (raw[1] == "-V" || raw[1] == "--version") {
        let version = colorful_version!();
        version.print_and_exit();
    }
    load_dotenv(); // before any thread exists
    run(raw).unwrap_or_else(|e| {
        eprintln!("{}", red(format!("{e:#}")));
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_dash_ua() {
        let v = ["idmrs", "-ua", "X", "-ua=Y", "--", "-ua"].map(String::from);
        assert_eq!(rewrite_ua(v.into_iter()), ["idmrs", "--user-agent", "X", "--user-agent=Y", "--", "-ua"]);
        Args::command().debug_assert();
    }
}
