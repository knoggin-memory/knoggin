# SPDX-License-Identifier: Apache-2.0
"""The LiteLLM dependency group, the network guard of the adapter tests, and LiteLLM's own fetches and
telemetry off."""

from __future__ import annotations

import pytest
from litellm.litellm_core_utils.offline_mode import is_offline_mode  # pyright: ignore[reportMissingTypeStubs]
from litellm.proxy.telemetry.settings import env_policy, load_settings

from ..frameworks import check_group, check_no_network


def test_the_group_installs_the_extra_and_import_knoggin_leaves_it_out() -> None:
    check_group("litellm", "litellm")


def test_no_connection_leaves_the_machine(no_network: list[str]) -> None:
    check_no_network(no_network)


def test_litellm_fetches_nothing_and_the_proxys_telemetry_stays_off_whatever_else_is_set(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    assert is_offline_mode()
    monkeypatch.setenv("LITELLM_TELEMETRY_GROUPS", "heartbeat,request_success")  # an admin's choice to send
    settings = load_settings()
    assert not isinstance(settings, Exception)
    assert env_policy(settings).locked_off
