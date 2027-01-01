# idmrs

Command line downloader, **Rust library** and HTTP **agent** for Internet Download Manager (IDM).
Rust port of [pyidm](https://github.com/cumulus13/pyidm) 0.58.11.

- Send links to IDM (referrer, cookies, post data, credentials, user agent, save path, add-only).
- Agent server (`--server`, Windows) with web panel, job queue and persistence.
- Python module (PyO3).
- Agent client (`--agent`) for Windows, Linux and macOS.
- Completion tracking by reading IDM's log files (`--wait`).
- Single binary, no Python.

```mermaid
flowchart LR
    C["CLI -A / curl / browser"] -->|HTTP| H["HTTP handler<br/>auth + validation"]
    H --> Q[(queue)] --> W["COM worker thread"] -->|SendLinkToIDM2| I[(IDM)]
    I -->|writes| L[(log files)] -->|tail| T[log watcher] --> J[(jobs)]
    J <--> F[(jobs.json)]
    H -.-> J
```

## Install

```
cargo install idmrs
```

or build from source: `cargo build --release`.

## Usage

```
idmrs "http://host/file.zip" -p D:\Downloads -o name.zip -r http://host/ -ua "Mozilla/5.0"
idmrs c                      # link(s) from the clipboard
idmrs links.txt -a           # one link per line, '#' = comment; add only
idmrs URL -w                 # wait; exit 0 complete, 2 otherwise

idmrs --server                                   # 127.0.0.1:8899, loopback only
idmrs --server --host 0.0.0.0 --token SECRET     # a token is required off loopback
idmrs -A 192.168.1.10:8899 --agent-token SECRET URL -w
```

`idmrs --help` lists every option.

If a local download fails, `idmrs --check-com` shows how IDM's type library, class and interface resolve,
without downloading anything. Exit code 1 means a link could not be handed to IDM.

## Configuration

`idm.ini` next to the executable (see `idm.ini.example`), written with
`idmrs --config section:option:value`; `idmrs --config doc` lists the names.

Precedence: command line, then `PYIDM_TOKEN` (tokens only), then `idm.ini`, then the environment
variable `SECTION_OPTION` (e.g. `AGENT_URL`), then the default. `./.env` is loaded and overrides the shell.

## Web panel

Open `http://127.0.0.1:8899/` while `idmrs --server` runs.

- Speed graph, counters, filters, dark / light / auto theme, works on phones.
- Queue: pause, hold, resume, retry, reorder, and a slot limit (needs IDM log tracking).
- Remove, delete with file, purge. A file is deleted only when IDM's own log named it, the job is
  complete, and the file was written after the job was sent.
- Notification center, browser notifications (https or localhost only), ntfy, Growl (GNTP),
  Telegram and webhook.
- Login: `idmrs --set-password` or the Settings tab; `idmrs --reset-password` removes it (restart the
  agent). The API token also works for signing in. Passwords are stored as argon2id hashes,
  5 failed logins per 5 minutes per address.
- Once a password is set, API clients without a browser session need `--token`.
- `panel.json` (next to `jobs.json`) holds the password hash and notification secrets. It is mode
  0600 on Unix; on Windows it has the permissions of your profile folder.

**Limits.** The queue is the agent's own: after a link is handed to IDM, pausing, stopping or deleting
it in IDM is not possible through IDM's COM interface. There is no percentage or ETA because the logs
read here carry no total size. Speed is the growth of the log's `downl` counter, taken as bytes.
Finished jobs disappear after `[server] job_ttl` seconds (default 3600; 0 keeps them).

Traffic is plain HTTP. Outside a trusted LAN put a TLS reverse proxy or a VPN in front.

## Python

```
pip install idmrs
```

See [python/README.md](python/README.md). Build locally with `cd python && maturin build --release`.

## HTTP API

| Endpoint | Auth | Description |
| --- | --- | --- |
| `GET /`, `/ui` | no | web UI |
| `GET /health` | no | `{"status","version","pending","watcher"}` |
| `POST /send`, `POST /add` | yes | `{"url" or "urls", path, output, referrer, cookie, post_data, username, password, confirm, user_agent, add_only}` returns 202 `{"queued","jobs"}` |
| `GET /jobs`, `GET /jobs/<id>` | yes | job(s) |
| `DELETE /jobs/<id>`, `POST /jobs/clear` | yes | remove from the list (IDM is not touched) |
| `GET /downloads` | yes | every download in IDM's logs |

Auth is `X-Token` or `Authorization: Bearer`. Without a token only loopback `Host` and same-origin
requests are accepted. POST needs `Content-Type: application/json`. Traffic is plain HTTP: use a VPN
or TLS reverse proxy outside a trusted LAN. The client accepts `https://` agent URLs.

States: `queued sending sent added connecting downloading finishing complete error cancelled removed
failed interrupted lost`.

`jobs.json` (`%APPDATA%\idmrs\jobs.json`, `~/.idmrs/jobs.json`) never contains passwords, user names,
cookies, post data or referrer.

Run at logon (same user session as IDM):

```
schtasks /Create /SC ONLOGON /TN idmrs-agent /TR "C:\path\idmrs.exe --server" /RL LIMITED
```

## Library

```rust
use idmrs::{AgentClient, DownloadMode, SendLinkRequest, SendOptions};
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    // local IDM (Windows)
    let req = SendLinkRequest::new("http://host/a.iso").mode(DownloadMode::AddOnly);
    idmrs::send_link(&req)?;

    // through an agent (any OS)
    let agent = AgentClient::new("192.168.1.10:8899", Some("SECRET".into()));
    let ids = agent.send(&["http://host/b.iso".into()], &SendOptions::default())?;
    for (id, view) in agent.wait(&ids, Some(Duration::from_secs(3600)))? {
        println!("{id}: {}", view.state);
    }
    Ok(())
}
```

`AgentServer` accepts any `Downloader` implementation, and `LogWatcher` can be used on its own.

## Differences from pyidm

- `--config` writes `idm.ini` next to the executable.
- With `-w`, a link IDM rejects counts as failed immediately instead of waiting for the timeout.
- `DELETE /jobs/<id>` on a queued job cancels it (pyidm still sends it), and links that were never
  sent are still queued after a restart, unless they carried credentials.
- The server prints its banner only after the port is bound, limits itself to 256 connections and
  times out idle ones after 30 s.
- `jobs.json` lives in an `idmrs` folder (same format as pyidm's).

## Tests

```
cargo test
cargo build && cargo build --example mock_agent
tests/wine_com.sh                    # runs idmrs.exe against a fake IDM COM server under Wine
python3 tests/webui.py                # browser test; needs playwright + chromium
python3 tests/parity.py ../pyidm      # compares with pyidm; needs envdot configset make_colors
```

## License

MIT (c) [Hadi Cahyadi](mailto:cumulus13@gmail.com)

[![Buy Me a Coffee](https://www.buymeacoffee.com/assets/img/custom_images/orange_img.png)](https://www.buymeacoffee.com/cumulus13)
[![Donate via Ko-fi](https://ko-fi.com/img/githubbutton_sm.svg)](https://ko-fi.com/cumulus13)

[Support me on Patreon](https://www.patreon.com/cumulus13)
