# SPDX-License-Identifier: Apache-2.0
"""The Pydantic AI dependency group, the network guard of the adapter tests, and instrumentation off."""

from __future__ import annotations

import os

import pytest
from opentelemetry import trace
from pydantic_ai import Agent, models
from pydantic_ai.models.test import TestModel

from ..frameworks import check_group, check_no_network


def test_the_group_installs_the_extra_and_import_knoggin_leaves_it_out() -> None:
    check_group("pydantic-ai", "pydantic_ai")


def test_no_connection_leaves_the_machine(no_network: list[str]) -> None:
    check_no_network(no_network)


def test_pydantic_ai_exports_no_trace_whatever_the_environment_says(monkeypatch: pytest.MonkeyPatch) -> None:
    # The exporters are off at the source: the switches of conftest.py, and no instrumentation for any agent.
    assert [os.environ[k] for k in ("OTEL_SDK_DISABLED", "LOGFIRE_SEND_TO_LOGFIRE")] == ["true", "false"]
    assert os.environ["OTEL_TRACES_EXPORTER"] == "none"
    agent = Agent(TestModel())
    assert Agent._instrument_default is False and agent.instrument is None
    assert agent._resolve_instrumentation_settings() is None
    # Nothing could send one anyway: the tracer provider is OpenTelemetry's own no-op, not an SDK's.
    assert type(trace.get_tracer_provider()).__module__.startswith("opentelemetry.trace")
    assert agent.run_sync("hi").output  # a scripted run records nothing: no span reaches a provider
    assert models.ALLOW_MODEL_REQUESTS is False
