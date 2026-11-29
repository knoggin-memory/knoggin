# SPDX-License-Identifier: Apache-2.0
"""The OpenAI Agents SDK dependency group, the network guard of the adapter tests, and tracing off."""

from __future__ import annotations

from agents import trace
from agents.tracing.traces import NoOpTrace

from ..frameworks import check_group, check_no_network


def test_the_group_installs_the_extra_and_import_knoggin_leaves_it_out() -> None:
    check_group("openai-agents", "agents")


def test_no_connection_leaves_the_machine(no_network: list[str]) -> None:
    check_no_network(no_network)


def test_the_sdk_makes_no_trace_to_export() -> None:
    assert isinstance(trace("probe"), NoOpTrace)
