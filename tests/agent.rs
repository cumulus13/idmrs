//! Server + client round trip with a fake downloader (no IDM needed).
use idmrs::{AgentClient, AgentServer, Downloader, LogWatcher, SendLinkRequest, SendOptions, ServerOptions};
use std::sync::Arc;
use std::time::Duration;

struct Mock;

impl Downloader for Mock {
    fn download(&self, req: &SendLinkRequest) -> Result<(), String> {
        if req.link.contains("fail") {
            Err("IDM rejected the link".into())
        } else {
            Ok(())
        }
    }
}

fn start(opts: ServerOptions, watcher: Option<LogWatcher>) -> idmrs::server::RunningServer {
    AgentServer::new(Arc::new(Mock), opts, watcher).unwrap().start().unwrap()
}

#[test]
fn send_track_persist_restore() {
    let dir = std::env::temp_dir().join(format!("idmrs-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let jobs = dir.join("state").join("jobs.json");
    let opts =
        || ServerOptions { port: 0, token: Some("t".into()), jobs_file: Some(jobs.clone()), ..Default::default() };
    let watcher = || Some(LogWatcher::new(Some(dir.clone()), 0.1));

    let mut server = start(opts(), watcher());
    let client = AgentClient::new(server.addr().to_string(), Some("t".into()));
    let urls = vec!["http://h/a.bin".to_string(), "http://h/fail.bin".to_string()];
    let secret = SendOptions { password: Some("TOPSECRET".into()), ..Default::default() };
    let ids = client.send(&urls, &secret).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(client.state(&ids[0]).unwrap(), "sent");
    assert_eq!(client.state(&ids[1]).unwrap(), "failed");

    let wrong = AgentClient::new(client.agent.clone(), Some("nope".into()));
    assert_eq!(wrong.jobs().unwrap_err().code, Some(401));

    std::fs::write(dir.join("1.log"), "Url http://h/a.bin\ntime 1, speed 2, downl 3\n").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(client.state(&ids[0]).unwrap(), "downloading");
    server.stop();
    assert!(!std::fs::read_to_string(&jobs).unwrap().contains("TOPSECRET"));

    // Restart: the running download is picked up again and can complete.
    let server = start(opts(), watcher());
    assert_eq!(server.restored(), 2);
    let client = AgentClient::new(server.addr().to_string(), Some("t".into()));
    std::fs::write(dir.join("1.log"), "Url http://h/a.bin\ntime 1, speed 2, downl 3\nDownload complete.\n").unwrap();
    let done = client.wait(&ids[..1], Some(Duration::from_secs(20))).unwrap();
    assert_eq!(done[&ids[0]].state, "complete");
    assert_eq!(client.clear().unwrap(), 2);
    assert!(client.jobs().unwrap().is_empty());
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn public_bind_needs_token() {
    let opts = ServerOptions { host: "0.0.0.0".into(), ..Default::default() };
    assert!(AgentServer::new(Arc::new(Mock), opts, None).is_err());
}
