# SPDX-License-Identifier: Apache-2.0
"""`knoggin.mcp.connection()` as LangChain's own MCP adapter takes it, against a live Knoggin: over the
installed program's stdio bridge, and over the address with an app's key."""

from __future__ import annotations

import asyncio
from pathlib import Path
from typing import Any

import pytest
from langchain_core._api import suppress_langchain_beta_warning

from knoggin.mcp import READING_TOOLS, WRITING_TOOLS, connection

from ...contract.conftest import Live
from ...daemon import binary

with suppress_langchain_beta_warning():  # the namespace is in beta, and says so on import
    from langchain.mcp import MCPAdapter


def tool_names(entry: dict[str, Any]) -> set[str]:
    async def names() -> set[str]:
        async with MCPAdapter({"mcpServers": {"knoggin": entry}}) as adapter:
            return {t.name for t in await adapter.list_tools()}

    return asyncio.run(names())


def test_the_entry_connects_and_serves_every_tool(
    live: Live, via: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if via == "socket":
        assert live.daemon is not None
        exe = binary()
        assert exe is not None
        # The program where `knoggin init` installs it, in a home of the test's own, and the daemon's home.
        installed = tmp_path / ".knoggin" / "bin" / "knoggin"
        installed.parent.mkdir(parents=True)
        installed.symlink_to(exe)
        monkeypatch.setenv("HOME", str(tmp_path))
        monkeypatch.setenv("KNOGGIN_HOME", str(live.daemon.home))
        entry = connection()
        assert (entry["command"], entry["args"]) == (str(installed), ["mcp"])
        assert entry["env"]["KNOGGIN_HOME"] == str(live.daemon.home)
        assert all(name.startswith("KNOGGIN_") for name in entry["env"])
    else:
        entry = connection(live.base_url, live.api_key)
    assert tool_names(entry) == set(READING_TOOLS) | set(WRITING_TOOLS)
