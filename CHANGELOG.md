# Changelog

## 0.2.10

### Fixed
- **Every local download failed** with `Class not registered (0x80040154)`: the type library GUID was
  used as the class id. The class and interface are now looked up by name in IDM's type library and
  called through `ICIDMLinkTransmitter2`, as pyidm does. Affects CLI, library, agent/web panel and Python.
- A link that could not be handed to IDM now gives exit code 1 (was 0).

### Added
- `--check-com`: verify IDM's COM interface without sending anything.
- A warning when `--agent-token` is given without an agent.

## 0.2.9

Rewrite following pyidm 0.58.11.

### Added
- Agent server (`--server`), web UI, job queue, `jobs.json` persistence.
- Agent client (`--agent`), `AgentClient`, `agent_send` / `agent_poll` / `agent_wait`.
- IDM log watcher and `--wait`.
- Web panel: login, speed graph, queue control, delete/purge, notification center, ntfy/GNTP/Telegram/webhook.
- `--set-password`, `--reset-password`.
- Python package `idmrs` (PyO3, abi3, CPython 3.9+) with wheels and PyPI release in CI.
- Text files of links as arguments, `-ua`, `.env` support.

### Changed (behaviour differs from 0.1.x)
- Local downloads without `-p` save to the current directory (as pyidm does), not to `[download] path`.
  `[download] path` is the agent server's default.
- Running without URLs no longer fails; without any argument it prints help and raises the IDM window.
- `send_link` now resolves `path_to_save` to an absolute path.

### Fixed
- `idm.ini` is read without treating `\` as an escape character.
- `DEBUG_VERBOSE` was inverted: the success message now shows unless verbose is set to 0/false/no/off.
- `CoUninitialize` is now also called when a COM call fails.
- COM errors include the description IDM returns.
