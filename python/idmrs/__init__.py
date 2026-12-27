"""Drive Internet Download Manager (IDM) from Python. Written in Rust."""

from ._idmrs import (
    AgentClient,
    AgentError,
    AgentServer,
    IdmError,
    LogWatcher,
    __version__,
    bring_to_top,
    require_com,
    send_link,
    set_panel_password,
)

__all__ = [
    "AgentClient",
    "AgentError",
    "AgentServer",
    "IdmError",
    "LogWatcher",
    "__version__",
    "bring_to_top",
    "require_com",
    "send_link",
    "set_panel_password",
]
