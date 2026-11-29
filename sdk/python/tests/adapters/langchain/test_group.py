# SPDX-License-Identifier: Apache-2.0
"""The LangChain dependency group, the network guard of the adapter tests, and LangSmith tracing off."""

from __future__ import annotations

from typing import Any, cast

import langsmith.utils
import pytest

from ..frameworks import check_group, check_no_network

# LangSmith's helpers are not fully typed in every release.
_LANGSMITH: Any = cast(Any, langsmith.utils)


def test_the_group_installs_the_extra_and_import_knoggin_leaves_it_out() -> None:
    check_group("langchain", "langchain")


def test_no_connection_leaves_the_machine(no_network: list[str]) -> None:
    check_no_network(no_network)


def test_langsmith_traces_nothing_whatever_the_environment_says(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("LANGCHAIN_TRACING", "true")  # the variable LangSmith reads last
    _LANGSMITH.get_env_var.cache_clear()  # LangSmith keeps what it read
    try:
        assert _LANGSMITH.tracing_is_enabled() is False
    finally:
        _LANGSMITH.get_env_var.cache_clear()
