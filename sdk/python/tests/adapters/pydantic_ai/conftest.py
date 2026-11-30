# SPDX-License-Identifier: Apache-2.0
"""Pydantic AI's tests send nothing anywhere: its instrumentation is off before any agent is made, the
OpenTelemetry and Logfire exporters are switched off by their own variables, and a model request that
is not scripted is refused.

Pydantic AI exports nothing by default: an agent is instrumented only by `Agent.instrument_all(...)`, an
`instrument=` setting or Logfire, and spans go nowhere without an OpenTelemetry SDK. The switches here keep
that so when a developer's environment says otherwise.
"""

import os
from collections.abc import Iterator

import pytest

os.environ["OTEL_SDK_DISABLED"] = "true"
os.environ["OTEL_TRACES_EXPORTER"] = "none"
os.environ["OTEL_METRICS_EXPORTER"] = "none"
os.environ["OTEL_LOGS_EXPORTER"] = "none"
os.environ["LOGFIRE_SEND_TO_LOGFIRE"] = "false"
os.environ["PYDANTIC_AI_NO_BANNER"] = "1"

from pydantic_ai import Agent, models  # after the switches above

Agent.instrument_all(False)


@pytest.fixture(autouse=True)
def no_model_requests() -> Iterator[None]:
    """A model that is not scripted would call a provider: refuse it."""
    with models.override_allow_model_requests(False):
        yield
