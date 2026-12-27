//! Agent server with a fake downloader, to try the API and web UI without IDM
//! (also on Linux). URLs containing "fail" are rejected.
//!
//!     cargo run --example mock_agent -- PORT LOG_DIR [JOBS_FILE] [TOKEN] [PANEL_JSON]

use idmrs::{AgentServer, Downloader, LogWatcher, SendLinkRequest, ServerOptions};
use std::sync::Arc;

struct Mock;

impl Downloader for Mock {
    fn download(&self, req: &SendLinkRequest) -> Result<(), String> {
        println!("{req:?}");
        if req.link.contains("fail") {
            return Err("IDM rejected the link".into());
        }
        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let opts = ServerOptions {
        port: a.get(1).and_then(|p| p.parse().ok()).unwrap_or(8899),
        jobs_file: a.get(3).filter(|f| !f.is_empty()).map(Into::into),
        token: a.get(4).filter(|t| !t.is_empty()).cloned(),
        settings_file: a.get(5).map(Into::into),
        ..Default::default()
    };
    let watcher = a.get(2).map(|d| LogWatcher::new(Some(d.into()), 0.2));
    let _server = AgentServer::new(Arc::new(Mock), opts, watcher)?.start()?;
    loop {
        std::thread::park();
    }
}
