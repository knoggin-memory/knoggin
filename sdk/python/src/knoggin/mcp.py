# SPDX-License-Identifier: Apache-2.0
"""Knoggin for any MCP client: the server entry, and the names of the tools it serves.

```python
from knoggin.mcp import connection
config = {"mcpServers": {"knoggin": connection()}}
```

Whether the client asks a person before a tool runs is the client's own setting.
"""

from __future__ import annotations

import os
from typing import Any

from ._config import resolve
from .cli import binary
from .errors import ConfigurationError

__all__ = ["READING_TOOLS", "WRITING_TOOLS", "connection"]

READING_TOOLS = [
    "get_context",
    "recall_memories",
    "get_memory",
    "find_similar_memories",
    "list_memories",
    "list_namespaces",
    "list_tags",
    "namespace_stats",
]
WRITING_TOOLS = [
    "store_memory",
    "store_memories",
    "supersede_memory",
    "reinforce_memory",
    "move_memories",
    "create_namespace",
    "update_namespace_policy",
    "forget_memory",
    "forget_memories",
    "delete_namespace",
]


def connection(base_url: str | None = None, api_key: str | None = None) -> dict[str, Any]:
    """The `mcpServers` entry for Knoggin, as LangChain's MCP adapter, FastMCP and other MCP clients take it.

    With an address (`base_url` or `KNOGGIN_BASE_URL`): its `/mcp` URL, with the key (`api_key` or
    `KNOGGIN_API_KEY`) as a bearer header. Without one: the installed program's stdio bridge,
    `~/.knoggin/bin/knoggin mcp`, with the `KNOGGIN_*` variables in `env`, since MCP clients hand a child
    process only a few variables such as `HOME` and `PATH`, and `api_key` as its `KNOGGIN_API_KEY`, which
    decides the store the bridge reaches. `ConfigurationError` when the program is not
    installed: this never downloads or starts anything.
    """
    settings = resolve(base_url, api_key, None, 30.0, 0)
    if settings.base_url is not None:
        entry: dict[str, Any] = {"url": f"{settings.base_url}/mcp"}
        if settings.api_key:
            entry["headers"] = {"Authorization": f"Bearer {settings.api_key}"}
        return entry
    exe = binary()
    if not exe.is_file():
        raise ConfigurationError(f"Knoggin is not installed at {exe}: run `knoggin init`")
    env = {k: v for k, v in os.environ.items() if k.startswith("KNOGGIN_")}
    if settings.api_key:  # the bridge reaches the store of this key: a given one beats the environment's
        env["KNOGGIN_API_KEY"] = settings.api_key
    return {"command": str(exe), "args": ["mcp"], "env": env}
