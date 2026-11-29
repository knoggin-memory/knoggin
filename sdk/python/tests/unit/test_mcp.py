# SPDX-License-Identifier: Apache-2.0
"""`knoggin.mcp.connection()`: the entry an MCP client takes, for a local install and for a server."""

from __future__ import annotations

import os
import subprocess
from pathlib import Path

import pytest

from knoggin import cli
from knoggin.errors import ConfigurationError
from knoggin.mcp import READING_TOOLS, WRITING_TOOLS, connection

from .conftest import BASE, KEY


@pytest.fixture
def home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """A home without Knoggin, where nothing may be installed or run, and no `KNOGGIN_*` variable is set."""
    monkeypatch.setenv("HOME", str(tmp_path))
    for name in [n for n in os.environ if n.startswith("KNOGGIN_")]:
        monkeypatch.delenv(name)

    def refused(*args: object, **kwargs: object) -> None:
        raise AssertionError("connection() ran a program")

    monkeypatch.setattr(subprocess, "run", refused)
    monkeypatch.setattr(subprocess, "Popen", refused)
    monkeypatch.setattr(cli, "install_binary", refused)
    return tmp_path


def test_locally_it_is_the_installed_programs_stdio_bridge_with_the_knoggin_variables(
    home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    exe = home / ".knoggin" / "bin" / "knoggin"
    exe.parent.mkdir(parents=True)
    exe.write_text("#!/bin/sh\n")
    monkeypatch.setenv("KNOGGIN_HOME", str(home / "elsewhere"))
    monkeypatch.setenv("KNOGGIN_API_KEY", KEY)
    monkeypatch.setenv("OPENAI_API_KEY", "not for knoggin")
    assert connection() == {
        "command": str(exe),
        "args": ["mcp"],
        "env": {"KNOGGIN_HOME": str(home / "elsewhere"), "KNOGGIN_API_KEY": KEY},
    }


def test_a_key_given_locally_is_the_one_the_bridge_uses_over_the_environments(
    home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    exe = home / ".knoggin" / "bin" / "knoggin"
    exe.parent.mkdir(parents=True)
    exe.write_text("#!/bin/sh\n")
    assert connection(api_key="kn_read_only_app_key")["env"] == {"KNOGGIN_API_KEY": "kn_read_only_app_key"}
    monkeypatch.setenv("KNOGGIN_API_KEY", "kn_read_write_key")
    assert connection(api_key="kn_read_only_app_key")["env"] == {"KNOGGIN_API_KEY": "kn_read_only_app_key"}


def test_without_the_program_it_says_to_run_init_and_installs_nothing(home: Path) -> None:
    with pytest.raises(ConfigurationError, match="run `knoggin init`"):
        connection()
    assert not (home / ".knoggin").exists()


def test_with_an_address_it_is_the_mcp_url_with_the_key(monkeypatch: pytest.MonkeyPatch, home: Path) -> None:
    assert connection(f"{BASE}/", KEY) == {"url": f"{BASE}/mcp", "headers": {"Authorization": f"Bearer {KEY}"}}
    monkeypatch.setenv("KNOGGIN_BASE_URL", BASE)
    assert connection() == {"url": f"{BASE}/mcp"}  # an MCP client that signs in itself
    monkeypatch.setenv("KNOGGIN_API_KEY", KEY)
    assert connection() == {"url": f"{BASE}/mcp", "headers": {"Authorization": f"Bearer {KEY}"}}


def test_a_key_never_goes_over_plain_http_to_another_machine(home: Path) -> None:
    with pytest.raises(ConfigurationError, match="plain http"):
        connection("http://memory.example.com", KEY)
    assert connection("http://127.0.0.1:7777", KEY)["url"] == "http://127.0.0.1:7777/mcp"


def test_the_tool_lists_split_the_eighteen_tools_by_whether_they_write() -> None:
    assert len(READING_TOOLS) == 8 and len(WRITING_TOOLS) == 10
    assert not set(READING_TOOLS) & set(WRITING_TOOLS)
    assert {"recall_memories", "get_context"} <= set(READING_TOOLS)
    assert {"store_memory", "forget_memory", "delete_namespace"} <= set(WRITING_TOOLS)
