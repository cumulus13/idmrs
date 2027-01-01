// File        : idmrs/src/lib.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : idmrs as a library. Rust port of pyidm (https://github.com/cumulus13/pyidm).
// Repo        : https://github.com/cumulus13/idmrs
// License     : MIT
//
//! # idmrs
//!
//! Drive Internet Download Manager (IDM) from Rust, run an HTTP agent that
//! forwards links to IDM, talk to such an agent from any OS, and track
//! downloads by tailing IDM's log files.
//!
//! ```no_run
//! use idmrs::{DownloadMode, SendLinkRequest};
//!
//! let req = SendLinkRequest::new("https://example.com/file.zip")
//!     .path_to_save(r"D:\Downloads")
//!     .mode(DownloadMode::AddOnly);
//! idmrs::send_link(&req)?;
//! # Ok::<(), anyhow::Error>(())
//! ```

pub mod client;
#[cfg(windows)]
pub mod com;
pub mod config;
mod http;
pub mod notify;
pub mod server;
pub mod watcher;

pub use client::{agent_get, agent_poll, agent_send, agent_wait, AgentClient, AgentError, SendOptions};
pub use config::Config;
pub use server::{
    default_jobs_file, set_panel_password, AgentServer, Downloader, ServerOptions, DEFAULT_HOST, DEFAULT_PORT,
};
pub use watcher::{is_final, LogWatcher, Status};

/// How IDM should treat a submitted link (the `lflag` of `SendLinkToIDM2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DownloadMode {
    #[default]
    Download,
    Confirm,
    AddOnly,
}

impl DownloadMode {
    /// Same precedence as `IDMan.download()`: confirm wins over add-only.
    pub fn from_flags(confirm: bool, add_only: bool) -> Self {
        if confirm {
            Self::Confirm
        } else if add_only {
            Self::AddOnly
        } else {
            Self::Download
        }
    }

    pub fn lflag(self) -> i32 {
        match self {
            Self::Confirm => 0,
            Self::Download => 1,
            Self::AddOnly => 2,
        }
    }
}

/// A request to send one link to IDM.
#[derive(Debug, Clone, Default)]
pub struct SendLinkRequest {
    pub link: String,
    pub referrer: Option<String>,
    pub cookie: Option<String>,
    pub post_data: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub path_to_save: Option<String>,
    pub output: Option<String>,
    pub user_agent: Option<String>,
    pub mode: DownloadMode,
}

macro_rules! setters {
    ($($name:ident),*) => {$(
        pub fn $name(mut self, v: impl Into<String>) -> Self {
            self.$name = Some(v.into());
            self
        }
    )*};
}

impl SendLinkRequest {
    pub fn new(link: impl Into<String>) -> Self {
        Self { link: link.into(), ..Default::default() }
    }

    setters!(referrer, cookie, post_data, user, password, path_to_save, output, user_agent);

    pub fn mode(mut self, v: DownloadMode) -> Self {
        self.mode = v;
        self
    }
}

/// `os.path.realpath()` equivalent without the `\\?\` prefix IDM cannot use.
pub fn real_path(p: &str) -> String {
    let path = std::path::Path::new(p);
    match std::fs::canonicalize(path) {
        Ok(c) => {
            let s = c.to_string_lossy().into_owned();
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                format!(r"\\{rest}")
            } else if let Some(rest) = s.strip_prefix(r"\\?\") {
                rest.to_string()
            } else {
                s
            }
        }
        Err(_) => std::path::absolute(path).map(|a| a.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string()),
    }
}

/// Fails unless local IDM (COM) can be used on this machine. Does not start IDM.
pub fn require_com() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        if com::idm_installed() {
            Ok(())
        } else {
            anyhow::bail!("It seem IDM (Internet Download Manager) not installed, please install first !")
        }
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!(
            "Local IDM (COM) is only available on Windows (this is '{}'). Send links to an agent server instead: idmrs -A http://HOST:8899 URL",
            std::env::consts::OS
        )
    }
}

/// Reports how IDM's COM interface resolves on this machine. Sends nothing.
pub fn diagnose_com() -> anyhow::Result<String> {
    require_com()?;
    #[cfg(windows)]
    {
        com::diagnose()
    }
    #[cfg(not(windows))]
    {
        unreachable!("require_com() always fails off Windows")
    }
}

/// Sends a link to IDM through COM. `path_to_save` is resolved to an absolute path.
pub fn send_link(req: &SendLinkRequest) -> anyhow::Result<()> {
    require_com()?;
    #[cfg(windows)]
    {
        let mut req = req.clone();
        req.path_to_save = req.path_to_save.filter(|p| !p.is_empty()).map(|p| real_path(&p));
        com::send_link_to_idm(&req)
    }
    #[cfg(not(windows))]
    {
        let _ = req;
        unreachable!("require_com() always fails off Windows")
    }
}

/// Brings IDM's main window to the foreground. No-op off Windows.
pub fn bring_to_top() {
    #[cfg(windows)]
    com::bring_to_top();
}

/// The [`Downloader`] used by the agent server and CLI: real IDM over COM.
pub struct IdmDownloader {
    /// Print "Link sent to IDM successfully." (`[debug] verbose`).
    pub announce: bool,
}

impl Downloader for IdmDownloader {
    fn download(&self, req: &SendLinkRequest) -> Result<(), String> {
        use colored::Colorize;
        match send_link(req) {
            Ok(()) => {
                if self.announce {
                    println!("\n {}", "Link sent to IDM successfully.".blue().on_bright_yellow());
                }
                Ok(())
            }
            Err(e) => {
                let msg = format!("{e:#}");
                println!("Error: {}", msg.as_str().bright_white().on_red());
                Err(msg)
            }
        }
    }
}
